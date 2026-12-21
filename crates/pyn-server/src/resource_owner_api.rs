//! Resource owners: groups of owners sharing one storage budget, managed by operators.

use axum::extract::State;
use axum::http::StatusCode;
use pyn_core::{AccountKind, UserId};
use pyn_proto as api;

use crate::caller::ServiceCaller;
use crate::extract::Path;
use crate::json::Json;
use crate::limits_api::{kind_dto, usage_dto};
use crate::{ApiResult, AppState};

fn resource_owner_dto(r: pyn_core::ResourceOwner) -> api::ResourceOwner {
    api::ResourceOwner {
        id: r.id,
        name: r.name,
        storage_bytes: r.storage_bytes,
        created_at: r.created_at,
    }
}

pub(crate) fn resource_owner_ref(r: Option<pyn_core::ResourceOwner>) -> Option<api::ResourceOwner> {
    r.map(resource_owner_dto)
}

fn member_dto(owner: UserId, kind: AccountKind) -> api::ResourceOwnerMember {
    api::ResourceOwnerMember {
        owner: owner.to_string(),
        kind: kind_dto(kind),
    }
}

#[utoipa::path(post, tag = "Usage and limits", summary = "Create a resource owner", path = "/v1/admin/resource-owners", operation_id = "create_resource_owner",
    request_body = api::CreateResourceOwnerRequest, responses(
    (status = 201, body = api::ResourceOwner, description = "created empty, with no limit"),
    (status = 400, body = api::ErrorBody, description = "invalid_request: a bad name"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required, or service_scope_required for a service credential without manage_limits"),
    (status = 409, body = api::ErrorBody, description = "resource_owner_exists"),
))]
pub(crate) async fn create_resource_owner(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Json(req): Json<api::CreateResourceOwnerRequest>,
) -> ApiResult<(StatusCode, Json<api::ResourceOwner>)> {
    let record = s.access.create_resource_owner(&who, &req.name).await?;
    Ok((StatusCode::CREATED, Json(resource_owner_dto(record))))
}

#[utoipa::path(get, tag = "Usage and limits", summary = "List resource owners", path = "/v1/admin/resource-owners", operation_id = "list_resource_owners",
    responses(
    (status = 200, body = api::ResourceOwnerListing, description = "every resource owner, ordered by name"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required, or service_scope_required for a service credential without manage_limits"),
))]
pub(crate) async fn list_resource_owners(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
) -> ApiResult<Json<api::ResourceOwnerListing>> {
    let all = s.access.list_resource_owners(&who).await?;
    Ok(Json(api::ResourceOwnerListing {
        resource_owners: all.into_iter().map(resource_owner_dto).collect(),
    }))
}

#[utoipa::path(get, tag = "Usage and limits", summary = "Get a resource owner and its members", path = "/v1/admin/resource-owners/{name}", operation_id = "get_resource_owner",
    params(("name" = String, Path, description = "a resource owner name")),
    responses(
    (status = 200, body = api::ResourceOwnerDetail, description = "the resource owner and its members"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required, or service_scope_required for a service credential without manage_limits"),
    (status = 404, body = api::ErrorBody, description = "resource_owner_not_found"),
))]
pub(crate) async fn get_resource_owner(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path(name): Path<String>,
) -> ApiResult<Json<api::ResourceOwnerDetail>> {
    let (record, members) = s.access.resource_owner(&who, &name).await?;
    Ok(Json(api::ResourceOwnerDetail {
        resource_owner: resource_owner_dto(record),
        members: members.into_iter().map(|(o, k)| member_dto(o, k)).collect(),
    }))
}

#[utoipa::path(delete, tag = "Usage and limits", summary = "Delete a resource owner", path = "/v1/admin/resource-owners/{name}", operation_id = "delete_resource_owner",
    params(("name" = String, Path, description = "a resource owner name")),
    responses(
    (status = 204, description = "deleted"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required, or service_scope_required for a service credential without manage_limits"),
    (status = 404, body = api::ErrorBody, description = "resource_owner_not_found"),
    (status = 409, body = api::ErrorBody, description = "resource_owner_not_empty: move its members out first"),
))]
pub(crate) async fn delete_resource_owner(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    s.access.delete_resource_owner(&who, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(patch, tag = "Usage and limits", summary = "Set a resource owner's limits", path = "/v1/admin/resource-owners/{name}/limits", operation_id = "set_resource_owner_limits",
    params(("name" = String, Path, description = "a resource owner name")),
    request_body = api::SetResourceOwnerLimitsRequest, responses(
    (status = 200, body = api::ResourceOwner, description = "lowering the limit below current use deletes nothing; it only stops growth"),
    (status = 400, body = api::ErrorBody, description = "invalid_request: a value out of range"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required (also a service credential acting on an administrator), or service_scope_required for a service credential without manage_limits"),
    (status = 404, body = api::ErrorBody, description = "resource_owner_not_found"),
))]
pub(crate) async fn set_resource_owner_limits(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path(name): Path<String>,
    Json(req): Json<api::SetResourceOwnerLimitsRequest>,
) -> ApiResult<Json<api::ResourceOwner>> {
    let record = match req.storage_bytes {
        Some(value) => {
            s.access
                .set_resource_owner_limit(&who, &name, value)
                .await?
        }
        None => s.access.resource_owner(&who, &name).await?.0,
    };
    Ok(Json(resource_owner_dto(record)))
}

#[utoipa::path(put, tag = "Usage and limits", summary = "Add an owner to a resource owner", path = "/v1/admin/resource-owners/{name}/members/{owner}", operation_id = "add_resource_owner_member",
    params(("name" = String, Path, description = "a resource owner name"),
           ("owner" = String, Path, description = "a user or organization name")),
    responses(
    (status = 200, body = api::ResourceOwner, description = "the owner is in the resource owner, out of the one it was in; nothing is deleted if that takes the group past its limit"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required (also a service credential acting on an administrator), or service_scope_required for a service credential without manage_limits"),
    (status = 404, body = api::ErrorBody, description = "resource_owner_not_found or user_not_found"),
))]
pub(crate) async fn add_resource_owner_member(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path((name, owner)): Path<(String, String)>,
) -> ApiResult<Json<api::ResourceOwner>> {
    let record = s
        .access
        .add_to_resource_owner(&who, &name, &UserId::new(owner))
        .await?;
    Ok(Json(resource_owner_dto(record)))
}

#[utoipa::path(delete, tag = "Usage and limits", summary = "Remove an owner from a resource owner", path = "/v1/admin/resource-owners/{name}/members/{owner}", operation_id = "remove_resource_owner_member",
    params(("name" = String, Path, description = "a resource owner name"),
           ("owner" = String, Path, description = "a user or organization name")),
    responses(
    (status = 204, description = "the owner is back in a group of its own; an owner that was not a member is left as it is"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required (also a service credential acting on an administrator), or service_scope_required for a service credential without manage_limits"),
    (status = 404, body = api::ErrorBody, description = "resource_owner_not_found or user_not_found"),
))]
pub(crate) async fn remove_resource_owner_member(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path((name, owner)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    s.access
        .remove_from_resource_owner(&who, &name, &UserId::new(owner))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(get, tag = "Usage and limits", summary = "Get a resource owner's usage", path = "/v1/admin/resource-owners/{name}/usage", operation_id = "resource_owner_usage",
    params(("name" = String, Path, description = "a resource owner name")),
    responses(
    (status = 200, body = api::ResourceOwnerUsage, description = "the members' use together and each member's"),
    (status = 403, body = api::ErrorBody, description = "server_admin_required, or service_scope_required for a service credential without manage_limits"),
    (status = 404, body = api::ErrorBody, description = "resource_owner_not_found"),
))]
pub(crate) async fn resource_owner_usage(
    State(s): State<AppState>,
    ServiceCaller(who): ServiceCaller,
    Path(name): Path<String>,
) -> ApiResult<Json<api::ResourceOwnerUsage>> {
    let report = s.repos.resource_owner_report(&who, &name).await?;
    Ok(Json(api::ResourceOwnerUsage {
        resource_owner: resource_owner_dto(report.resource_owner),
        usage: usage_dto(report.usage, true),
        members: report
            .members
            .into_iter()
            .map(|(owner, kind, used)| api::ResourceOwnerMemberUsage {
                owner: owner.to_string(),
                kind: kind_dto(kind),
                usage: usage_dto(used, true),
            })
            .collect(),
    }))
}
