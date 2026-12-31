//! Config backup export and restore endpoints.
//!
//! Export returns one JSON document with every configuration table — enough to
//! recreate an instance, minus usage history. Restore merges such a document
//! back in atomically (upsert by id, never delete), verifies the encryption
//! key up front via the backup's `key_check` sentinel, records itself in the
//! audit log in the same transaction, and re-syncs the Redis hot caches
//! afterwards so the data plane picks the restored config up immediately. A
//! failed re-sync is reported in the answer (`cache_sync_error`), not as an
//! error: the restore stands, and `POST /api/v1/resync` retries only the sync.

use std::collections::{BTreeSet, HashMap, HashSet};

use axum::extract::State;
use axum::http::HeaderMap;
use axum::Json;
use obleth_config::{
    pepper_is_set, AppSettingBackup, BackupData, BackupEncryption, ConfigBackup,
    ModelEndpointBackup, RestoreReport, BACKUP_FORMAT, BACKUP_VERSION,
};
use obleth_redis::SavedSetting;
use obleth_store::CryptoError;
use uuid::Uuid;

use crate::ssrf::{SsrfPolicy, VERIFY_TEMPLATE_PLACEHOLDERS};
use crate::stored_secrets::{key_servers, server_of};
use crate::{audit_actor, resync_resolvers, AdminError, AdminState, Result};

#[utoipa::path(
    get, path = "/api/v1/backup/export", tag = "backup",
    responses((status = 200, body = ConfigBackup))
)]
pub(crate) async fn export_backup(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Result<Json<ConfigBackup>> {
    let data = state.store.export_backup_data().await?;
    let destinations = serde_json::to_string(&secret_destinations(&data))
        .map_err(|e| AdminError::Internal(format!("backup destinations: {e}")))?;
    let backup = ConfigBackup {
        format: BACKUP_FORMAT.to_string(),
        version: BACKUP_VERSION,
        exported_at: chrono::Utc::now(),
        gateway_version: env!("CARGO_PKG_VERSION").to_string(),
        encryption: BackupEncryption {
            cipher_enabled: state.store.cipher_enabled(),
            key_check: state.store.backup_key_check(),
            api_key_pepper_set: pepper_is_set(),
            destinations: state.store.seal_backup_destinations(&destinations),
        },
        data,
    };
    // Audit counts only: the payload itself carries ciphertext and key hashes.
    state
        .audit(
            &headers,
            "export_backup",
            "gateway",
            "backup",
            entity_counts(&backup.data),
        )
        .await?;
    Ok(Json(backup))
}

#[utoipa::path(
    post, path = "/api/v1/backup/restore", tag = "backup",
    request_body = ConfigBackup,
    responses((status = 200, body = RestoreReport))
)]
pub(crate) async fn restore_backup(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Json(body): Json<ConfigBackup>,
) -> Result<Json<RestoreReport>> {
    if body.format != BACKUP_FORMAT {
        return Err(AdminError::BadRequest(format!(
            "not an obleth config backup (format {:?})",
            body.format
        )));
    }
    if body.version != BACKUP_VERSION {
        return Err(AdminError::BadRequest(format!(
            "unsupported backup version {} (this gateway supports version {})",
            body.version, BACKUP_VERSION
        )));
    }

    // Prove the encryption keys match before any database write.
    match &body.encryption.key_check {
        Some(key_check) => state
            .store
            .verify_backup_key_check(key_check)
            .map_err(|e| match e {
                CryptoError::Decrypt => AdminError::BadRequest(
                    "this backup was created with a different OBLETH_ENCRYPTION_KEY; \
                     restoring it requires the same key"
                        .into(),
                ),
                CryptoError::KeyMissing => AdminError::BadRequest(
                    "this backup contains encrypted secrets but OBLETH_ENCRYPTION_KEY \
                     is not set on this instance"
                        .into(),
                ),
                CryptoError::Malformed => {
                    AdminError::BadRequest("the backup's encryption key check is malformed".into())
                }
            })?,
        // No key check (exporter had the cipher disabled) — but reject if the
        // data still carries ciphertext we could never decrypt.
        None => {
            if !state.store.cipher_enabled() && contains_ciphertext(&body.data) {
                return Err(AdminError::BadRequest(
                    "this backup contains encrypted secrets but OBLETH_ENCRYPTION_KEY \
                     is not set on this instance"
                        .into(),
                ));
            }
        }
    }

    // Restored rows are dispatched to by the data plane and boons without any
    // further check, so hold the whole document to the same destination policy
    // the individual forms enforce — before the first write.
    validate_backup_destinations(&state.ssrf, &body.data).await?;
    verify_secret_destinations(&state, &body).await?;

    // A pepper mismatch can't be detected from the opaque hashes; surface it
    // as a warning so the operator knows restored keys may need rotation.
    let mut warnings = Vec::new();
    if !body.data.api_keys.is_empty() && body.encryption.api_key_pepper_set != pepper_is_set() {
        warnings.push(
            "the backup and this instance differ on OBLETH_API_KEY_PEPPER; restored API keys \
             will not authenticate until the pepper matches or the keys are rotated"
                .to_string(),
        );
    }
    let mut detail = entity_counts(&body.data);
    if let Some(obj) = detail.as_object_mut() {
        obj.insert(
            "source_exported_at".into(),
            serde_json::json!(body.exported_at),
        );
        obj.insert(
            "source_gateway_version".into(),
            serde_json::json!(body.gateway_version),
        );
        obj.insert("warnings".into(), serde_json::json!(warnings));
    }
    // The audit row commits with the restore.
    let mut report = state
        .store
        .restore_backup_data(&body.data, &audit_actor(&headers), detail)
        .await?;
    report.warnings.extend(warnings);

    // Re-sync the Redis hot caches so the data plane sees the restored config
    // without waiting for its periodic refresh: the same pass as
    // POST /api/v1/resync, which also prunes entries the backup no longer has.
    // The restore stands either way; a failure is reported for that retry.
    if let Err(e) = resync_resolvers(&state).await {
        tracing::warn!(error = %e, "a restored backup was saved but the resolver cache was not rebuilt");
        report.cache_sync_error = Some(e.to_string());
    }
    // Alert settings and the global ceiling apply from memory: reload them
    // here and tell the other replicas. Auto-router, boons and retention are
    // picked up by the proxy's poll loop.
    state.replica_settings().reload_all().await;
    for which in [SavedSetting::Alerts, SavedSetting::Capacity] {
        crate::publish_setting(&state, which).await;
    }

    Ok(Json(report))
}

/// A stored secret, as its ciphertext, and a server it is sent to.
type SecretDestination = (String, String);

/// Every encrypted secret in `data` with every server the gateway would send
/// it to, following the same rules as the data plane: endpoints without a key
/// use the model's, and a model's headers go to all of its endpoints. Secrets
/// in plain text are left out: whoever holds the file can read those.
fn secret_destinations(data: &BackupData) -> BTreeSet<SecretDestination> {
    let mut out = BTreeSet::new();
    let mut add = |secret: Option<&str>, servers: &BTreeSet<String>| {
        if let Some(secret) = secret.filter(|s| is_ciphertext(s)) {
            out.extend(servers.iter().map(|s| (secret.to_string(), s.clone())));
        }
    };
    let only = |url: &str| -> BTreeSet<String> { server_of(url).into_iter().collect() };
    let mut endpoints: HashMap<Uuid, Vec<&ModelEndpointBackup>> = HashMap::new();
    for e in &data.model_endpoints {
        endpoints.entry(e.model_id).or_default().push(e);
        add(e.api_key.as_deref(), &only(&e.api_base));
    }
    for m in &data.models {
        let own = endpoints.get(&m.id).map_or(&[][..], Vec::as_slice);
        let key_servers = key_servers(
            &m.api_base,
            &m.verify_api_base,
            own.iter()
                .map(|e| (e.api_base.as_str(), e.api_key.is_some())),
        );
        add(m.api_key.as_deref(), &key_servers);
        let header_servers: BTreeSet<String> = std::iter::once(m.api_base.as_str())
            .chain(own.iter().map(|e| e.api_base.as_str()))
            .filter_map(server_of)
            .collect();
        for value in m.upstream_headers.values() {
            add(Some(value), &header_servers);
        }
    }
    for s in &data.mcp_servers {
        add(s.auth_header.as_deref(), &only(&s.upstream_url));
    }
    for setting in &data.app_settings {
        for cluster in slurm_clusters_of(setting).as_array().into_iter().flatten() {
            let text = |field: &str| cluster.get(field).and_then(|v| v.as_str());
            let server = only(text("slurmrestd_url").unwrap_or_default());
            add(text("slurm_jwt"), &server);
            add(text("hf_token"), &server);
        }
        if setting.key == "alerts" {
            let text = |pointer: &str| setting.value.pointer(pointer).and_then(|v| v.as_str());
            let host = text("/email/smtp_host").unwrap_or_default();
            let port = setting.value.pointer("/email/smtp_port");
            let server = format!(
                "smtp://{}:{}",
                host.trim().to_ascii_lowercase(),
                port.and_then(|p| p.as_u64()).unwrap_or_default()
            );
            add(text("/email/password"), &BTreeSet::from([server]));
        }
    }
    out
}

/// The Slurm clusters a settings row holds. Older backups carry one cluster as
/// the `slurm` row.
fn slurm_clusters_of(setting: &AppSettingBackup) -> serde_json::Value {
    match setting.key.as_str() {
        obleth_store::SLURM_CLUSTERS_SETTING => setting.value.clone(),
        obleth_store::LEGACY_SLURM_SETTING => {
            obleth_store::legacy_slurm_setting_as_clusters(&setting.value)
        }
        _ => serde_json::Value::Null,
    }
}

/// What the gateway would hold after the restore, as far as secrets and
/// addresses go: the backup's rows over the present ones.
fn after_restore(mut now: BackupData, backup: &BackupData) -> BackupData {
    fn over<T: Clone, K: PartialEq>(now: &mut Vec<T>, new: &[T], key: impl Fn(&T) -> K) {
        now.retain(|row| !new.iter().any(|n| key(n) == key(row)));
        now.extend_from_slice(new);
    }
    over(&mut now.models, &backup.models, |m| m.id);
    over(&mut now.model_endpoints, &backup.model_endpoints, |e| e.id);
    over(&mut now.mcp_servers, &backup.mcp_servers, |s| s.id);
    over(&mut now.app_settings, &backup.app_settings, |s| {
        s.key.clone()
    });
    now
}

/// Refuse a backup whose encrypted secrets would go to servers they were not
/// entered for. The file carries secrets as ciphertext, but whoever can
/// restore one could edit an address in it and be sent the secret behind it.
/// A pairing is accepted when the exporting gateway sealed it into the file,
/// or when this gateway sends the same secret to that server today.
async fn verify_secret_destinations(state: &AdminState, backup: &ConfigBackup) -> Result<()> {
    if state.restore_unverified_backups || !contains_ciphertext(&backup.data) {
        return Ok(());
    }
    let sealed: BTreeSet<SecretDestination> = match &backup.encryption.destinations {
        None => BTreeSet::new(),
        Some(sealed) => state
            .store
            .open_backup_destinations(sealed)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .ok_or_else(|| {
                AdminError::BadRequest(
                    "the backup's list of secret destinations is damaged or was made with \
                     another OBLETH_ENCRYPTION_KEY"
                        .into(),
                )
            })?,
    };
    let mut now = state.store.export_backup_data().await?;
    // Replicas the provisioner launched come and go on their own, and may use
    // their model's key.
    let launched: HashSet<Uuid> = state
        .store
        .all_model_endpoints()
        .await?
        .into_iter()
        .filter(|e| e.launched)
        .map(|e| e.id)
        .collect();
    now.model_endpoints.retain(|e| !launched.contains(&e.id));
    let open = |secret: &str| state.store.open_stored_secret(secret);
    let sent_today: HashSet<(String, String)> = secret_destinations(&now)
        .into_iter()
        .filter_map(|(secret, server)| Some((open(&secret)?, server)))
        .collect();
    let refused: BTreeSet<String> = secret_destinations(&after_restore(now, &backup.data))
        .into_iter()
        .filter(|pair| !sealed.contains(pair))
        .filter(|(secret, server)| {
            !open(secret).is_some_and(|s| sent_today.contains(&(s, server.clone())))
        })
        .map(|(_, server)| server)
        .collect();
    if refused.is_empty() {
        return Ok(());
    }
    let servers = refused.into_iter().collect::<Vec<_>>().join(", ");
    Err(AdminError::BadRequest(
        if backup.encryption.destinations.is_some() {
            format!(
            "the restore would send stored secrets to servers they were not saved for: {servers}. \
             The addresses in the file, or endpoints added since, differ from the backup as it \
             was exported"
        )
        } else {
            format!(
            "this backup does not show which servers its encrypted secrets belong to, as backups \
             of releases before v2.18.0 do not, and this gateway does not send them to: {servers}. \
             If you trust the file, start the gateway with OBLETH_RESTORE_UNVERIFIED_BACKUPS=1, \
             restore, and remove the setting again"
        )
        },
    ))
}

/// How many of each thing the backup holds, for the audit row: every
/// collection in `BackupData`.
fn entity_counts(data: &BackupData) -> serde_json::Value {
    serde_json::json!({
        "fairshare_groups": data.fairshare_groups.len(),
        "tenants": data.tenants.len(),
        "api_keys": data.api_keys.len(),
        "models": data.models.len(),
        "model_endpoints": data.model_endpoints.len(),
        "mcp_servers": data.mcp_servers.len(),
        "app_settings": data.app_settings.len(),
        "model_families": data.model_families.len(),
        "managed_models": data.managed_models.len(),
        "recipes": data.recipes.len(),
    })
}

/// True when any secret in the backup carries `enc:v1:` ciphertext: the
/// secret columns, and the settings rows, whose values hold encrypted
/// tokens (the Slurm JWT and Hugging Face token) as opaque JSON.
fn contains_ciphertext(data: &BackupData) -> bool {
    let enc = |v: &Option<String>| v.as_deref().is_some_and(is_ciphertext);
    data.models.iter().any(|m| enc(&m.api_key))
        || data.model_endpoints.iter().any(|e| enc(&e.api_key))
        || data.mcp_servers.iter().any(|s| enc(&s.auth_header))
        || data
            .app_settings
            .iter()
            .any(|s| json_has_ciphertext(&s.value))
}

fn is_ciphertext(value: &str) -> bool {
    value.starts_with("enc:v1:")
}

/// Any string anywhere in the value that is ciphertext.
fn json_has_ciphertext(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => is_ciphertext(s),
        serde_json::Value::Array(items) => items.iter().any(json_has_ciphertext),
        serde_json::Value::Object(fields) => fields.values().any(json_has_ciphertext),
        _ => false,
    }
}

/// One outbound URL a restore would register.
struct Destination {
    label: String,
    url: String,
    /// A per-model URL template rather than a literal URL.
    template: bool,
}

/// Every outbound destination a restore would register — model, endpoint and
/// MCP upstreams plus the URLs inside `app_settings` — checked against the
/// SSRF policy the create/update forms use. The first blocked entry fails the
/// whole restore so nothing is written.
async fn validate_backup_destinations(policy: &SsrfPolicy, data: &BackupData) -> Result<()> {
    validate_destinations(policy, backup_destinations(data)).await
}

fn backup_destinations(data: &BackupData) -> Vec<Destination> {
    let literal = |label: String, url: &str| Destination {
        label,
        url: url.to_string(),
        template: false,
    };
    let mut out = Vec::new();
    for m in &data.models {
        out.push(literal(
            format!("model '{}' api_base", m.model_name),
            &m.api_base,
        ));
        out.push(literal(
            format!("model '{}' verify_api_base", m.model_name),
            &m.verify_api_base,
        ));
    }
    for e in &data.model_endpoints {
        out.push(literal(format!("endpoint '{}'", e.name), &e.api_base));
    }
    for s in &data.mcp_servers {
        out.push(literal(format!("MCP server '{}'", s.name), &s.upstream_url));
    }
    // Settings documents are opaque JSON here; pick out the fields the gateway
    // sends credentials to (webhook path, Slurm JWT, model upstream keys).
    for setting in &data.app_settings {
        // Same rule as the Slurm cluster form: a cluster that is off may
        // carry a URL this host can't resolve; it is checked when turned on
        // and before every test ping.
        for cluster in slurm_clusters_of(setting).as_array().into_iter().flatten() {
            if cluster.get("enabled").and_then(|v| v.as_bool()) != Some(true) {
                continue;
            }
            if let Some(url) = cluster.get("slurmrestd_url").and_then(|v| v.as_str()) {
                let name = cluster.get("name").and_then(|v| v.as_str()).unwrap_or("");
                out.push(literal(
                    format!("Slurm cluster '{name}' slurmrestd_url"),
                    url,
                ));
            }
        }
        let fields: &[(&str, bool)] = match setting.key.as_str() {
            "alerts" => &[("/slack_webhook_url", false)],
            "energy" => &[("/prometheus_url", false)],
            "boons" => &[("/speculation/verify_url_template", true)],
            _ => &[],
        };
        for (pointer, template) in fields {
            if let Some(url) = setting.value.pointer(pointer).and_then(|v| v.as_str()) {
                out.push(Destination {
                    label: format!("setting '{}' {}", setting.key, &pointer[1..]),
                    url: url.to_string(),
                    template: *template,
                });
            }
        }
    }
    out
}

async fn validate_destinations(policy: &SsrfPolicy, targets: Vec<Destination>) -> Result<()> {
    for d in targets {
        // An empty URL is not a destination; older exports may carry one for
        // rows that were never dispatched to.
        let url = d.url.trim();
        if url.is_empty() {
            continue;
        }
        let checked = if d.template {
            policy
                .validate_template(url, VERIFY_TEMPLATE_PLACEHOLDERS)
                .await
        } else {
            policy.validate(url).await
        };
        checked.map_err(|e| AdminError::BadRequest(format!("backup {}: {e}", d.label)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dest(label: &str, url: &str) -> Destination {
        Destination {
            label: label.to_string(),
            url: url.to_string(),
            template: false,
        }
    }

    async fn check(url: &str) -> Result<()> {
        validate_destinations(&SsrfPolicy::default(), vec![dest("model 'm'", url)]).await
    }

    #[tokio::test]
    async fn metadata_destinations_fail_the_restore_with_the_entry_named() {
        let err = check("http://169.254.169.254/latest/meta-data/")
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("model 'm'"), "{msg}");
        assert!(matches!(err, AdminError::BadRequest(_)));
    }

    #[tokio::test]
    async fn local_upstreams_and_empty_urls_pass() {
        assert!(check("http://127.0.0.1:8000/v1").await.is_ok());
        assert!(check("http://10.1.2.3:8000/v1").await.is_ok());
        assert!(check("").await.is_ok());
        assert!(check("   ").await.is_ok());
    }

    #[tokio::test]
    async fn stops_at_the_first_blocked_entry() {
        let targets = vec![
            dest("model 'ok'", "http://127.0.0.1:8000"),
            dest("endpoint 'bad'", "http://[fe80::1]/"),
            dest("MCP server 'later'", "http://169.254.169.254/"),
        ];
        let msg = validate_destinations(&SsrfPolicy::default(), targets)
            .await
            .unwrap_err()
            .to_string();
        assert!(msg.contains("endpoint 'bad'"), "{msg}");
    }

    #[test]
    fn an_encrypted_slurm_token_in_the_settings_counts_as_ciphertext() {
        let mut data = BackupData::default();
        assert!(!contains_ciphertext(&data));
        data.app_settings.push(setting(
            "slurm",
            serde_json::json!({ "host": "login1", "slurm_jwt": "enc:v1:abc", "hf_token": "" }),
        ));
        assert!(contains_ciphertext(&data));
        let counts = entity_counts(&data);
        assert_eq!(counts["app_settings"], 1);
        assert_eq!(counts["managed_models"], 0);
        assert_eq!(counts["recipes"], 0);
        assert_eq!(counts["model_families"], 0);
    }

    fn setting(key: &str, value: serde_json::Value) -> obleth_config::AppSettingBackup {
        obleth_config::AppSettingBackup {
            key: key.to_string(),
            value,
        }
    }

    #[tokio::test]
    async fn settings_urls_are_validated_and_named() {
        let cases = [
            (
                setting(
                    "alerts",
                    serde_json::json!({ "slack_webhook_url": "http://169.254.169.254/hook" }),
                ),
                "setting 'alerts' slack_webhook_url",
            ),
            (
                setting(
                    "energy",
                    serde_json::json!({ "prometheus_url": "http://[fe80::1]:9090" }),
                ),
                "setting 'energy' prometheus_url",
            ),
            (
                setting(
                    "slurm",
                    serde_json::json!({
                        "enabled": true, "slurmrestd_url": "http://100.100.100.200:6820"
                    }),
                ),
                "Slurm cluster 'default' slurmrestd_url",
            ),
            (
                setting(
                    "slurm_clusters",
                    serde_json::json!([
                        { "name": "east", "enabled": false,
                          "slurmrestd_url": "http://169.254.169.254:6820" },
                        { "name": "west", "enabled": true,
                          "slurmrestd_url": "http://100.100.100.200:6820" },
                    ]),
                ),
                "Slurm cluster 'west' slurmrestd_url",
            ),
            (
                setting(
                    "boons",
                    serde_json::json!({
                        "speculation": { "verify_url_template": "http://169.254.169.254/{model}" }
                    }),
                ),
                "setting 'boons' speculation/verify_url_template",
            ),
            (
                setting(
                    "boons",
                    serde_json::json!({
                        "speculation": { "verify_url_template": "http://{model}@10.0.0.5:8000/v1" }
                    }),
                ),
                "setting 'boons' speculation/verify_url_template",
            ),
        ];
        for (s, expected) in cases {
            let data = BackupData {
                app_settings: vec![s],
                ..Default::default()
            };
            let msg = validate_backup_destinations(&SsrfPolicy::default(), &data)
                .await
                .unwrap_err()
                .to_string();
            assert!(msg.contains(expected), "{msg}");
        }
    }

    #[tokio::test]
    async fn disabled_slurm_host_templates_and_unrelated_settings_pass() {
        let data = BackupData {
            app_settings: vec![
                setting(
                    "boons",
                    serde_json::json!({
                        "speculation": {
                            "verify_url_template": "http://{upstream}.serving.svc.cluster.local:8000/{model}/v1"
                        }
                    }),
                ),
                setting("usage_retention", serde_json::json!({ "days": 30 })),
                // Disabled: even a blocked or unresolvable URL is not a
                // destination until the configuration is enabled.
                setting(
                    "slurm",
                    serde_json::json!({
                        "enabled": false, "slurmrestd_url": "http://169.254.169.254:6820"
                    }),
                ),
            ],
            ..Default::default()
        };
        assert!(validate_backup_destinations(&SsrfPolicy::default(), &data)
            .await
            .is_ok());
    }
}
