//! Looking an owner name up: a user or an organization.

use axum::extract::State;
use pyn_core::{AccountKind, UserId};
use pyn_proto as api;

use crate::caller::OptionalCaller;
use crate::extract::Path;
use crate::json::Json;
use crate::{ApiResult, AppState};

#[utoipa::path(get, tag = "Users", summary = "Look up whether a name is a user or an organization", path = "/v1/owners/{owner}",
    params(("owner" = String, Path, description = "a user's or an organization's name")),
    responses((status = 200, body = api::PublicOwner, description = "readable signed out on a public server; the canonical name and what it belongs to"),
              (status = 401, body = api::ErrorBody, description = "credentials were sent but are not valid, or signed out on a private server"),
              (status = 404, body = api::ErrorBody, description = "owner_not_found: no such name, or an account that is disabled or not yet approved, with the same answer for each")))]
pub(crate) async fn get_owner(
    State(s): State<AppState>,
    _: OptionalCaller,
    Path(owner): Path<String>,
) -> ApiResult<Json<api::PublicOwner>> {
    let (name, kind) = s.access.public_owner(&UserId::new(owner)).await?;
    Ok(Json(api::PublicOwner {
        name: name.to_string(),
        kind: match kind {
            AccountKind::User => api::OwnerKind::User,
            AccountKind::Org => api::OwnerKind::Org,
        },
    }))
}
