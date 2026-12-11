//! External routes for K3s image delivery and node discovery.
use crate::{cluster::Role, db, error::AppError, state::AppState};
use axum::{
    extract::{DefaultBodyLimit, Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::net::{IpAddr, SocketAddr};
use uuid::Uuid;

#[derive(Serialize)]
struct RegisteredNode {
    node_id: String,
    address: String,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/images/nodes", get(nodes))
        .route("/api/v1/images/export", post(super::v1::submit_export))
        .route(
            "/api/v1/images/distribute",
            post(super::v1::submit_distribution),
        )
        .route("/api/v1/jobs/{id}", get(job_status))
        .layer(DefaultBodyLimit::max(1024 * 1024))
}

const TOKEN_KEY: &str = "image_api_token_sha256";

/// These management routes are merged into the console's login-protected router.
pub(super) fn token_routes() -> Router<AppState> {
    Router::new().route(
        "/api/images/integration-token",
        get(token_status).post(issue_token).delete(revoke_token),
    )
}

fn require_token_operator(state: &AppState, headers: &HeaderMap) -> Result<(), AppError> {
    if state.cluster.role != Role::Master {
        return Err(AppError::conflict("请在主节点管理镜像接口令牌"));
    }
    if crate::auth::current_auth_user(state, headers)?.is_none() {
        return Err(AppError::unauthorized("请先登录或登录已过期"));
    }
    Ok(())
}

async fn token_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, AppError> {
    require_token_operator(&state, &headers)?;
    let conn = state.db.lock().map_err(|_| AppError::internal("db lock"))?;
    let configured = db::cluster_setting(&conn, TOKEN_KEY)?.is_some_and(|value| !value.is_empty());
    Ok(Json(serde_json::json!({"configured": configured})))
}

async fn issue_token(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    require_token_operator(&state, &headers)?;
    let token = format!("cui_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    {
        let conn = state.db.lock().map_err(|_| AppError::internal("db lock"))?;
        db::set_cluster_setting(&conn, TOKEN_KEY, &format!("{:x}", Sha256::digest(token.as_bytes())))?;
    }
    // The full credential is returned only when issued; subsequent reads expose status only.
    let mut response = Json(serde_json::json!({"token": token})).into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn revoke_token(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, AppError> {
    require_token_operator(&state, &headers)?;
    let conn = state.db.lock().map_err(|_| AppError::internal("db lock"))?;
    db::set_cluster_setting(&conn, TOKEN_KEY, "")?;
    Ok(Json(serde_json::json!({"configured": false})))
}

fn token_matches(expected: &str, presented: &str) -> bool {
    let digest = format!("{:x}", Sha256::digest(presented.as_bytes()));
    expected.len() == digest.len()
        && expected.bytes().zip(digest.bytes()).fold(0u8, |result, (left, right)| result | (left ^ right)) == 0
}

pub(super) fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), AppError> {
    if state.cluster.role != Role::Master {
        return Err(AppError::conflict("镜像集成接口须连接主节点"));
    }
    let token_hash = {
        let conn = state.db.lock().map_err(|_| AppError::internal("db lock"))?;
        db::cluster_setting(&conn, TOKEN_KEY)?
            .filter(|value| !value.is_empty())
            .ok_or_else(|| AppError::unauthorized("请在 update 的镜像页面生成集成令牌"))?
    };
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(|| AppError::unauthorized("镜像集成令牌无效"))?;
    if !token_matches(&token_hash, presented) {
        return Err(AppError::unauthorized("镜像集成令牌无效"));
    }
    Ok(())
}

async fn job_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Response, super::v1::ApiError> {
    authorize(&state, &headers)?;
    let job = super::v1::find_job(&state, id)?.ok_or_else(|| {
        super::v1::ApiError::new(StatusCode::NOT_FOUND, "JOB_NOT_FOUND", "镜像任务不存在")
    })?;
    Ok(Json(job).into_response())
}

async fn nodes(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<RegisteredNode>>, AppError> {
    authorize(&state, &headers)?;
    let connection = state.db.lock().map_err(|_| AppError::internal("db lock"))?;
    let mut query = connection.prepare("SELECT id,addr FROM cluster_nodes ORDER BY id")?;
    let rows = query.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut registered = Vec::new();
    for row in rows {
        let (node_id, address) = row?;
        let ip = address
            .parse::<SocketAddr>()
            .map(|socket| socket.ip())
            .or_else(|_| address.parse::<IpAddr>());
        if let Ok(ip) = ip {
            registered.push(RegisteredNode {
                node_id,
                address: ip.to_string(),
            });
        }
    }
    Ok(Json(registered))
}
