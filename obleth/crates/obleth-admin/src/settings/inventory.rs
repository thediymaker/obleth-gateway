//! Cluster inventory settings and their test (see [`crate::inventory`]).

use super::*;
use obleth_config::ClusterInventorySettings;

use crate::inventory::InventoryTest;

/// The settings with surrounding blanks trimmed off what is typed in.
fn trimmed(mut s: ClusterInventorySettings) -> ClusterInventorySettings {
    for source in [&mut s.gpu, &mut s.accelerator, &mut s.cpu] {
        source.resource = source.resource.trim().to_string();
        source.node_selector = source.node_selector.trim().to_string();
    }
    s
}

#[utoipa::path(
    get, path = "/api/v1/settings/inventory", tag = "settings",
    responses((status = 200, body = ClusterInventorySettings))
)]
pub(crate) async fn get_inventory_settings(
    State(state): State<AdminState>,
) -> Result<Json<ClusterInventorySettings>> {
    Ok(Json(
        state
            .store
            .get_inventory_settings()
            .await?
            .unwrap_or_default(),
    ))
}

#[utoipa::path(
    put, path = "/api/v1/settings/inventory", tag = "settings",
    request_body = ClusterInventorySettings,
    responses((status = 200, body = ClusterInventorySettings), (status = 400))
)]
pub(crate) async fn put_inventory_settings(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Json(body): Json<ClusterInventorySettings>,
) -> Result<Json<ClusterInventorySettings>> {
    let settings = trimmed(body);
    settings.validate().map_err(AdminError::BadRequest)?;
    state.store.put_inventory_settings(&settings).await?;
    state.inventory.forget().await;
    state
        .audit(
            &headers,
            "set_inventory_settings",
            "settings",
            "inventory",
            serde_json::to_value(&settings).unwrap_or_default(),
        )
        .await?;
    Ok(Json(settings))
}

#[utoipa::path(
    post, path = "/api/v1/settings/inventory/test", tag = "settings",
    request_body = ClusterInventorySettings,
    responses((status = 200, body = InventoryTest), (status = 400))
)]
pub(crate) async fn test_inventory(
    State(state): State<AdminState>,
    Json(body): Json<ClusterInventorySettings>,
) -> Result<Json<InventoryTest>> {
    let settings = trimmed(body);
    settings.validate().map_err(AdminError::BadRequest)?;
    Ok(Json(state.inventory.test(&settings).await))
}
