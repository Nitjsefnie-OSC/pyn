//! An organization's repository defaults.

use crate::extract::Path;
use crate::json::Json;
use std::str::FromStr;

use axum::extract::State;
use pyn_core::{OrgSettings, OrgSettingsChange, Role, UserId};
use pyn_proto as api;

use crate::caller::OrgCaller;
use crate::{ApiResult, AppState};

fn info(settings: OrgSettings) -> api::OrgSettingsInfo {
    api::OrgSettingsInfo {
        exclusive_read_only: settings.exclusive_read_only,
        base_role: settings.base_role.map(|r| r.to_string()),
        agent_tokens: settings.agent_tokens,
    }
}

#[utoipa::path(get, tag = "Organizations", summary = "Get organization settings", path = "/v1/orgs/{org}/settings",
    params(("org" = String, Path, description = "the organization's name")),
    responses((status = 200, body = api::OrgSettingsInfo),
              (status = 403, body = api::ErrorBody, description = "not_org_owner, or a token without the organization grant"),
              (status = 404, body = api::ErrorBody, description = "org_not_found")))]
pub(crate) async fn get_org_settings(
    State(s): State<AppState>,
    OrgCaller(who): OrgCaller,
    Path(org): Path<String>,
) -> ApiResult<Json<api::OrgSettingsInfo>> {
    Ok(Json(info(
        s.access.org_settings(&who, &UserId::new(org)).await?,
    )))
}

#[utoipa::path(put, tag = "Organizations", summary = "Set organization settings", path = "/v1/orgs/{org}/settings",
    params(("org" = String, Path, description = "the organization's name")),
    request_body = api::SetOrgSettingsRequest,
    responses((status = 200, body = api::OrgSettingsInfo, description = "the settings after the change"),
              (status = 400, body = api::ErrorBody, description = "invalid_request: an unknown base role"),
              (status = 403, body = api::ErrorBody, description = "not_org_owner, agent_not_allowed, or a token without the organization grant"),
              (status = 404, body = api::ErrorBody, description = "org_not_found")))]
pub(crate) async fn set_org_settings(
    State(s): State<AppState>,
    OrgCaller(who): OrgCaller,
    Path(org): Path<String>,
    Json(req): Json<api::SetOrgSettingsRequest>,
) -> ApiResult<Json<api::OrgSettingsInfo>> {
    let org = UserId::new(org);
    let change = OrgSettingsChange {
        exclusive_read_only: req.exclusive_read_only,
        base_role: req.base_role.as_deref().map(Role::from_str).transpose()?,
        agent_tokens: req.agent_tokens,
    };
    Ok(Json(info(
        s.access.set_org_settings(&who, &org, change).await?,
    )))
}
