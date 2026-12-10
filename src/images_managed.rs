//! External routes for K3s image delivery and node discovery.
use crate::{cluster::Role, error::AppError, state::AppState};
use axum::{
    extract::{DefaultBodyLimit, Path, State},
    http::{header, HeaderMap, StatusCode},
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

pub(super) fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), AppError> {
    if state.cluster.role != Role::Master {
        return Err(AppError::conflict("镜像集成接口须连接主节点"));
    }
    let token = std::env::var("CANGLING_IMAGE_API_TOKEN")
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::conflict("镜像集成令牌未配置"))?;
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(|| AppError::unauthorized("镜像集成令牌无效"))?;
    let difference = Sha256::digest(token.as_bytes())
        .iter()
        .zip(Sha256::digest(presented.as_bytes()).iter())
        .fold(0u8, |result, (left, right)| result | (left ^ right));
    if difference != 0 {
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
