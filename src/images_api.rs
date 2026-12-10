//! Integration API for exporting and distributing image archives.
use super::bundle::{Bundle, ImageDigests};
use super::{
    archive_response, download_to, hex_digest, import_tar, normalize_arch, runtime_image_report,
    valid_image_reference, ImportStarted,
};
use crate::cluster::{load_or_create_node_id, server::list_cluster_nodes, Role, TOKEN_HEADER};
use crate::{error::AppError, state::AppState};
use anyhow::{anyhow, ensure, Context};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Component, Path as FsPath, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

const EXPORT_URL: &str = "/api/cluster/images/bundles/export";
const IMPORT_URL: &str = "/api/cluster/images/bundles/import";
const ARCHIVE_URL: &str = "/api/cluster/images/bundles/archive";
const NODE_TIMEOUT: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Export {
    source_node_id: Option<String>,
    images: Vec<String>,
    platforms: Option<Vec<String>>,
    tar_path: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Distribution {
    tar_path: PathBuf,
    targets: Targets,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum Targets {
    All,
    Selected { node_ids: Vec<String> },
}

#[derive(Debug, Serialize, Deserialize)]
struct ExportImages {
    images: Vec<String>,
    platforms: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ImportImages {
    job_id: Uuid,
    sha256: String,
    size_bytes: u64,
    platform: String,
    images: ImageDigests,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Queued,
    Running,
    Succeeded,
    PartialSuccess,
    Failed,
}

impl Status {
    fn active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Failure {
    code: String,
    message: String,
}

impl Failure {
    fn new(code: &str, message: impl ToString) -> Self {
        Self {
            code: code.into(),
            message: message.to_string(),
        }
    }
}

#[derive(Debug)]
pub(super) struct ApiError(StatusCode, Failure);

impl ApiError {
    pub(super) fn new(status: StatusCode, code: &str, message: impl ToString) -> Self {
        Self(status, Failure::new(code, message))
    }

    fn bad(code: &str, message: impl ToString) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    fn conflict(code: &str, message: impl ToString) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    fn missing(code: &str, message: impl ToString) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

impl From<AppError> for ApiError {
    fn from(error: AppError) -> Self {
        let (status, code) = match &error {
            AppError::Unauthorized(_) => (StatusCode::UNAUTHORIZED, "UNAUTHORIZED"),
            AppError::BadRequest(_) => (StatusCode::BAD_REQUEST, "INVALID_REQUEST"),
            AppError::NotFound(_) => (StatusCode::NOT_FOUND, "NOT_FOUND"),
            AppError::Conflict(_) => (StatusCode::CONFLICT, "CONFLICT"),
            AppError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR"),
        };
        Self::new(status, code, error)
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(error: rusqlite::Error) -> Self {
        AppError::from(error).into()
    }
}

impl From<io::Error> for ApiError {
    fn from(error: io::Error) -> Self {
        AppError::from(error).into()
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(error: serde_json::Error) -> Self {
        AppError::internal(error.to_string()).into()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NodeProgress {
    node_id: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    received_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Failure>,
}

impl NodeProgress {
    fn queued(node_id: &str) -> Self {
        Self {
            node_id: node_id.to_owned(),
            status: "queued".into(),
            received_bytes: None,
            total_bytes: None,
            error: None,
        }
    }

    fn success(&self) -> bool {
        matches!(self.status.as_str(), "imported" | "already_present")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExportResult {
    filename: String,
    size_bytes: u64,
    sha256: String,
    platforms: Vec<String>,
    image_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Job {
    job_id: Uuid,
    status_url: String,
    operation: String,
    tar_path: PathBuf,
    status: Status,
    phase: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    nodes: Vec<NodeProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<DistributionProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<ExportResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Failure>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DistributionProgress {
    completed_nodes: usize,
    total_nodes: usize,
}

impl Job {
    fn queued(job_id: Uuid, operation: &str, path: PathBuf) -> Self {
        Self {
            job_id,
            status_url: format!("/api/v1/jobs/{job_id}"),
            operation: operation.into(),
            tar_path: path,
            status: Status::Queued,
            phase: "queued".into(),
            nodes: Vec::new(),
            progress: None,
            result: None,
            error: None,
        }
    }

    fn fail(&mut self, error: Failure) {
        for node in &mut self.nodes {
            if !node.success() && node.status != "failed" {
                node.status = "failed".into();
                node.error = Some(error.clone());
            }
        }
        self.phase = "done".into();
        self.error = Some(error);
        if self.nodes.is_empty() {
            self.status = Status::Failed;
        } else {
            self.finish_distribution();
        }
    }

    fn finish_distribution(&mut self) {
        let successes = self.nodes.iter().filter(|node| node.success()).count();
        self.status = if successes == self.nodes.len() {
            Status::Succeeded
        } else if successes == 0 {
            Status::Failed
        } else {
            Status::PartialSuccess
        };
        self.phase = "done".into();
        self.update_node_counts();
    }

    fn update_node_counts(&mut self) {
        self.progress = Some(DistributionProgress {
            completed_nodes: self
                .nodes
                .iter()
                .filter(|node| node.success() || node.status == "failed")
                .count(),
            total_nodes: self.nodes.len(),
        });
    }
}

fn db(state: &AppState) -> Result<std::sync::MutexGuard<'_, Connection>, ApiError> {
    state
        .db
        .lock()
        .map_err(|_| AppError::internal("db lock").into())
}

pub(super) fn find_job(state: &AppState, id: Uuid) -> Result<Option<Job>, ApiError> {
    let data: Option<String> = db(state)?
        .query_row(
            "SELECT data FROM image_api_jobs WHERE id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(data.as_deref().map(serde_json::from_str).transpose()?)
}

fn replay(
    connection: &Connection,
    operation: &str,
    key: &str,
    fingerprint: &str,
) -> Result<Option<Job>, ApiError> {
    let existing: Option<(String, String)> = connection
        .query_row(
            "SELECT fingerprint,data FROM image_api_jobs WHERE operation = ?1 AND request_key = ?2",
            params![operation, key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match existing {
        Some((hash, data)) if hash == fingerprint => Ok(Some(serde_json::from_str(&data)?)),
        Some(_) => Err(ApiError::conflict(
            "IDEMPOTENCY_CONFLICT",
            "幂等键已用于不同参数",
        )),
        None => Ok(None),
    }
}

fn insert(
    connection: &Connection,
    job: &Job,
    key: &str,
    fingerprint: &str,
) -> Result<(), ApiError> {
    connection.execute(
        "INSERT INTO image_api_jobs (id,operation,request_key,fingerprint,tar_path,active,data)
         VALUES (?1,?2,?3,?4,?5,1,?6)",
        params![
            job.job_id.to_string(),
            job.operation,
            key,
            fingerprint,
            job.tar_path.to_str(),
            serde_json::to_string(job)?
        ],
    )?;
    Ok(())
}

fn save(connection: &Connection, job: &Job) -> Result<(), ApiError> {
    connection.execute(
        "UPDATE image_api_jobs SET active = ?2, data = ?3 WHERE id = ?1",
        params![
            job.job_id.to_string(),
            job.status.active(),
            serde_json::to_string(job)?
        ],
    )?;
    Ok(())
}

fn save_job(state: &AppState, job: &Job) -> Result<(), ApiError> {
    let connection = db(state)?;
    save(&connection, job)
}

pub fn recover_image_api_jobs(state: &AppState) -> anyhow::Result<()> {
    if state.cluster.role != Role::Master {
        return Ok(());
    }
    let connection = state.db.lock().map_err(|_| anyhow!("db lock"))?;
    let mut statement = connection
        .prepare("SELECT id, operation, tar_path, data FROM image_api_jobs WHERE active = 1")?;
    let records = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3).ok(),
            ))
        })?
        .collect::<Vec<_>>();
    for record in records {
        let (id, operation, tar_path, data) = match record {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(%error, "无法读取镜像 API 任务记录");
                continue;
            }
        };
        let Ok(job_id) = Uuid::parse_str(&id) else {
            tracing::warn!(%id, "镜像 API 任务 ID 无效");
            if let Err(error) =
                connection.execute("UPDATE image_api_jobs SET active = 0 WHERE id = ?1", [&id])
            {
                tracing::warn!(%id, %error, "无法停用无效镜像 API 任务");
            }
            continue;
        };
        let tar_path = PathBuf::from(tar_path);
        let decoded = data
            .as_deref()
            .and_then(|data| serde_json::from_str::<Job>(data).ok())
            .filter(|job| {
                job.job_id == job_id && job.operation == operation && job.tar_path == tar_path
            });
        let (job, temporary) = match decoded {
            Some(mut job) => {
                let temporary = (job.operation == "export").then(|| staging_path(&job));
                // The result is recorded before publishing. A hard link proves this job published the file.
                if job.result.is_some()
                    && temporary
                        .as_ref()
                        .is_some_and(|temp| same_file(temp, &job.tar_path))
                {
                    job.status = Status::Succeeded;
                    job.phase = "done".into();
                }
                if job.status.active() {
                    job.result = None;
                    job.fail(Failure::new(
                        "JOB_INTERRUPTED",
                        "主节点重启中断了任务，请用新的幂等键重试",
                    ));
                }
                (job, temporary)
            }
            None => {
                tracing::warn!(%job_id, "镜像 API 任务记录无效");
                let mut job = Job::queued(job_id, &operation, tar_path);
                job.fail(Failure::new(
                    "JOB_RECOVERY_FAILED",
                    "镜像任务记录无法恢复，请用新的幂等键重试",
                ));
                (job, None)
            }
        };
        if let Err(error) = save(&connection, &job) {
            tracing::warn!(%job_id, error = %error.1.message, "无法保存恢复后的镜像 API 任务");
        } else if let Some(temp) = temporary {
            let _ = fs::remove_file(temp);
        }
    }
    Ok(())
}

fn same_file(first: &FsPath, second: &FsPath) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(first)
        .ok()
        .zip(fs::symlink_metadata(second).ok())
        .is_some_and(|(first, second)| {
            first.is_file()
                && second.is_file()
                && first.dev() == second.dev()
                && first.ino() == second.ino()
        })
}

fn request_identity(
    headers: &HeaderMap,
    request: &impl Serialize,
) -> Result<(String, String), ApiError> {
    let key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value.bytes().all(|byte| byte.is_ascii_graphic())
        })
        .ok_or_else(|| {
            ApiError::bad(
                "IDEMPOTENCY_KEY_REQUIRED",
                "需要有效的 Idempotency-Key 请求头",
            )
        })?;
    let fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(request)?));
    Ok((key.to_owned(), fingerprint))
}

fn submit_response(job: Job) -> Response {
    let status = if job.status.active() {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    (status, Json(job)).into_response()
}

fn path_error(message: &str) -> ApiError {
    ApiError::bad("INVALID_TAR_PATH", message)
}

fn tar_path(state: &AppState, path: &FsPath, create_parents: bool) -> Result<PathBuf, ApiError> {
    let configured = std::env::var_os("CANGLING_IMAGE_TAR_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/opt/cangling/image-exports"));
    if !configured.is_absolute()
        || configured.parent().is_none()
        || path.to_str().is_none()
        || path.extension().and_then(|ext| ext.to_str()) != Some("tar")
        || !path.is_absolute()
        || path.components().any(|part| part == Component::ParentDir)
    {
        return Err(path_error("请提供镜像包目录内的 .tar 绝对路径"));
    }
    if create_parents {
        fs::create_dir_all(&configured)?;
    }
    let root = configured
        .canonicalize()
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => ApiError::missing("TAR_NOT_FOUND", "镜像包目录不存在"),
            _ => error.into(),
        })?;
    let monitored = state
        .images_dir
        .canonicalize()
        .unwrap_or_else(|_| state.images_dir.clone());
    if root.parent().is_none() {
        return Err(path_error("镜像包目录不能是文件系统根目录"));
    }
    let relative = path
        .strip_prefix(&configured)
        .or_else(|_| path.strip_prefix(&root))
        .map_err(|_| path_error("TAR 必须位于配置的镜像包目录内"))?;
    if root.join(relative).starts_with(monitored) {
        return Err(path_error("TAR 路径必须位于自动部署监控目录之外"));
    }
    let mut resolved = root;
    let name = relative
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.chars().any(char::is_control))
        .ok_or_else(|| path_error("TAR 文件名无效"))?;
    for part in relative.parent().unwrap_or(FsPath::new("")).components() {
        let Component::Normal(part) = part else {
            return Err(path_error("TAR 路径无效"));
        };
        resolved.push(part);
        match fs::symlink_metadata(&resolved) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(path_error("TAR 路径必须使用普通目录")),
            Err(error) if error.kind() == io::ErrorKind::NotFound && create_parents => {
                fs::create_dir(&resolved)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(ApiError::missing("TAR_NOT_FOUND", "镜像 TAR 不存在"));
            }
            Err(error) => return Err(error.into()),
        }
    }
    resolved.push(name);
    if resolved.to_str().is_none() {
        return Err(path_error("TAR 路径须为 UTF-8"));
    }
    Ok(resolved)
}

fn regular_tar(path: &FsPath) -> Result<(), ApiError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(path_error("TAR 必须是普通文件")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(ApiError::missing("TAR_NOT_FOUND", "镜像 TAR 不存在"))
        }
        Err(error) => Err(error.into()),
    }
}

fn active_export(connection: &Connection, path: &FsPath) -> Result<bool, ApiError> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM image_api_jobs WHERE operation = 'export' AND tar_path = ?1 AND active = 1)",
        [path.to_str()], |row| row.get(0),
    )?)
}

fn platform(arch: &str) -> Option<String> {
    normalize_arch(arch).map(|arch| format!("linux/{arch}"))
}

fn local_platform() -> Option<String> {
    platform(std::env::consts::ARCH)
}

fn validate_export(images: &ExportImages) -> anyhow::Result<()> {
    ensure!(
        !images.images.is_empty()
            && images
                .images
                .iter()
                .all(|image| valid_image_reference(image)),
        "请提供带标签或摘要的镜像引用"
    );
    ensure!(
        !images.platforms.is_empty()
            && images
                .platforms
                .iter()
                .all(|platform| matches!(platform.as_str(), "linux/amd64" | "linux/arm64")),
        "仅支持 linux/amd64 和 linux/arm64"
    );
    Ok(())
}

pub(super) async fn submit_export(
    State(state): State<AppState>,
    headers: HeaderMap,
    payload: Result<Json<Export>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, ApiError> {
    super::managed::authorize(&state, &headers)?;
    let Json(mut request) = payload
        .map_err(|error| ApiError::new(error.status(), "INVALID_REQUEST", error.body_text()))?;
    request.images.sort();
    request.images.dedup();
    if let Some(platforms) = &mut request.platforms {
        platforms.sort();
        platforms.dedup();
    }
    let (key, fingerprint) = request_identity(&headers, &request)?;
    let (job, images, remote) = {
        let connection = db(&state)?;
        if let Some(job) = replay(&connection, "export", &key, &fingerprint)? {
            return Ok(submit_response(job));
        }
        let self_id = load_or_create_node_id(&state.paths);
        let (remote, source_platform) = match request.source_node_id {
            None => (None, local_platform()),
            Some(id) if id == self_id => (None, local_platform()),
            Some(id) => {
                let node = list_cluster_nodes(&connection)?
                    .into_iter()
                    .find(|node| node.id == id && node.role == "worker")
                    .ok_or_else(|| ApiError::missing("SOURCE_NODE_NOT_FOUND", "源节点未登记"))?;
                if node.status != "online" {
                    return Err(ApiError::conflict("SOURCE_NODE_OFFLINE", "源节点离线"));
                }
                (
                    Some(node.addr),
                    node.host.and_then(|host| platform(&host.cpu.arch)),
                )
            }
        };
        let platforms = request
            .platforms
            .or_else(|| source_platform.map(|value| vec![value]))
            .ok_or_else(|| {
                ApiError::bad(
                    "INVALID_PLATFORM",
                    "无法识别源节点平台，请显式指定 platforms",
                )
            })?;
        let images = ExportImages {
            images: request.images,
            platforms,
        };
        validate_export(&images).map_err(|error| ApiError::bad("INVALID_REQUEST", error))?;
        let path = tar_path(&state, &request.tar_path, true)?;
        if active_export(&connection, &path)? || fs::symlink_metadata(&path).is_ok() {
            return Err(ApiError::conflict(
                "TAR_ALREADY_EXISTS",
                "目标路径已有 TAR 或打包任务",
            ));
        }
        let job = Job::queued(Uuid::new_v4(), "export", path);
        insert(&connection, &job, &key, &fingerprint)?;
        (job, images, remote)
    };
    let response = submit_response(job.clone());
    tokio::spawn(run_export(state, job, images, remote));
    Ok(response)
}

struct Target {
    id: String,
    connection: Option<String>,
    platform: Option<String>,
    online: bool,
}

fn target_snapshot(
    connection: &Connection,
    state: &AppState,
    selection: Targets,
) -> Result<Vec<Target>, ApiError> {
    let self_id = load_or_create_node_id(&state.paths);
    let mut nodes = vec![Target {
        id: self_id.clone(),
        connection: None,
        platform: local_platform(),
        online: true,
    }];
    for node in list_cluster_nodes(connection)? {
        if node.id != self_id && node.role == "worker" {
            nodes.push(Target {
                id: node.id,
                connection: Some(node.addr),
                platform: node.host.and_then(|host| platform(&host.cpu.arch)),
                online: node.status == "online",
            });
        }
    }
    match selection {
        Targets::All => Ok(nodes),
        Targets::Selected { node_ids } if node_ids.is_empty() => {
            Err(ApiError::bad("INVALID_TARGETS", "请至少选择一个目标节点"))
        }
        Targets::Selected { node_ids } => {
            for id in &node_ids {
                if !nodes.iter().any(|node| node.id == *id) {
                    return Err(ApiError::missing(
                        "TARGET_NODE_NOT_FOUND",
                        format!("目标节点 {id} 未登记"),
                    ));
                }
            }
            nodes.retain(|node| node_ids.contains(&node.id));
            Ok(nodes)
        }
    }
}

pub(super) async fn submit_distribution(
    State(state): State<AppState>,
    headers: HeaderMap,
    payload: Result<Json<Distribution>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, ApiError> {
    super::managed::authorize(&state, &headers)?;
    let Json(mut request) = payload
        .map_err(|error| ApiError::new(error.status(), "INVALID_REQUEST", error.body_text()))?;
    if let Targets::Selected { node_ids } = &mut request.targets {
        node_ids.sort();
        node_ids.dedup();
    }
    let (key, fingerprint) = request_identity(&headers, &request)?;
    let (job, targets) = {
        let connection = db(&state)?;
        if let Some(job) = replay(&connection, "distribute", &key, &fingerprint)? {
            return Ok(submit_response(job));
        }
        let path = tar_path(&state, &request.tar_path, false)?;
        if active_export(&connection, &path)? {
            return Err(ApiError::conflict("TAR_NOT_READY", "镜像 TAR 正在打包"));
        }
        regular_tar(&path)?;
        let targets = target_snapshot(&connection, &state, request.targets)?;
        let mut job = Job::queued(Uuid::new_v4(), "distribute", path);
        job.nodes = targets
            .iter()
            .map(|target| NodeProgress::queued(&target.id))
            .collect();
        job.update_node_counts();
        insert(&connection, &job, &key, &fingerprint)?;
        (job, targets)
    };
    let response = submit_response(job.clone());
    tokio::spawn(run_distribution(state, job, targets));
    Ok(response)
}

fn staging_path(job: &Job) -> PathBuf {
    job.tar_path.with_file_name(format!(".{}.part", job.job_id))
}

struct StagedFile(PathBuf);

impl StagedFile {
    async fn on_image_disk(state: &AppState, name: String) -> io::Result<Self> {
        let directory = state.images_dir.join(".image-api-staging");
        tokio::fs::create_dir_all(&directory).await?;
        Ok(Self(directory.join(name)))
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn finish_background(state: &AppState, job: &mut Job, result: Result<(), Failure>) {
    if let Err(error) = result {
        job.result = None;
        job.fail(error);
    }
    if let Err(error) = save_job(state, job) {
        tracing::error!(job_id = %job.job_id, error = %error.1.message, "无法保存镜像任务结果");
    }
}

async fn run_export(state: AppState, mut job: Job, images: ExportImages, remote: Option<String>) {
    let temporary = StagedFile(staging_path(&job));
    let result = export_to_path(&state, &mut job, &images, remote.as_deref(), &temporary.0).await;
    finish_background(&state, &mut job, result);
}

async fn export_to_path(
    state: &AppState,
    job: &mut Job,
    images: &ExportImages,
    remote: Option<&str>,
    temporary: &FsPath,
) -> Result<(), Failure> {
    job.status = Status::Running;
    phase(state, job, "exporting")?;
    if let Some(address) = remote {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(NODE_TIMEOUT)
            .build()
            .map_err(|error| Failure::new("EXPORT_FAILED", error))?;
        let mut response = client
            .post(format!("http://{address}{EXPORT_URL}"))
            .header(
                TOKEN_HEADER,
                state.cluster.token.as_deref().unwrap_or_default(),
            )
            .json(images)
            .send()
            .await
            .map_err(|error| Failure::new("EXPORT_FAILED", error))?;
        if !response.status().is_success() {
            let status = response.status();
            let details = response.chunk().await.ok().flatten().unwrap_or_default();
            return Err(Failure::new(
                "EXPORT_FAILED",
                format!(
                    "源节点返回 HTTP {status}: {}",
                    String::from_utf8_lossy(&details[..details.len().min(8192)])
                ),
            ));
        }
        phase(state, job, "transferring_to_master")?;
        let mut file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(temporary)
            .await
            .map_err(|error| Failure::new("TRANSFER_FAILED", error))?;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| Failure::new("TRANSFER_FAILED", error))?
        {
            file.write_all(&chunk)
                .await
                .map_err(|error| Failure::new("TRANSFER_FAILED", error))?;
        }
        file.sync_all()
            .await
            .map_err(|error| Failure::new("TRANSFER_FAILED", error))?;
    } else {
        let _guard = state.image_runtime_import_lock.lock().await;
        ctr_export(temporary, images)
            .await
            .map_err(|error| Failure::new("EXPORT_FAILED", error))?;
        tokio::fs::File::open(temporary)
            .await
            .map_err(|error| Failure::new("EXPORT_FAILED", error))?
            .sync_all()
            .await
            .map_err(|error| Failure::new("EXPORT_FAILED", error))?;
    }
    phase(state, job, "verifying")?;
    let bundle = read_bundle(temporary).await?;
    bundle
        .verify_export(&images.images, &images.platforms)
        .map_err(|error| Failure::new("IMAGE_CONTENT_MISSING", error))?;
    job.result = Some(ExportResult {
        filename: job
            .tar_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        size_bytes: bundle.size_bytes,
        sha256: bundle.sha256,
        platforms: images.platforms.clone(),
        image_count: images.images.len(),
    });
    phase(state, job, "publishing")?;
    tokio::fs::hard_link(temporary, &job.tar_path)
        .await
        .map_err(|error| {
            let code = if error.kind() == io::ErrorKind::AlreadyExists {
                "TAR_ALREADY_EXISTS"
            } else {
                "EXPORT_FAILED"
            };
            Failure::new(code, error)
        })?;
    job.status = Status::Succeeded;
    job.phase = "done".into();
    Ok(())
}

fn phase(state: &AppState, job: &mut Job, phase: &str) -> Result<(), Failure> {
    job.phase = phase.into();
    persist_job(state, job)
}

fn persist_job(state: &AppState, job: &Job) -> Result<(), Failure> {
    save_job(state, job).map_err(|error| error.1)
}

async fn read_bundle(path: &FsPath) -> Result<Bundle, Failure> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || Bundle::read(&path))
        .await
        .map_err(|error| Failure::new("INVALID_TAR", error))?
        .map_err(|error| Failure::new("INVALID_TAR", error))
}

// Read the local content graph before contacting a registry. An incomplete platform
// is fetched once, then the same graph is checked again before a single export.
async fn local_images() -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    let output = ctr_output(&["images", "list"]).await?;
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .skip(1)
        .filter_map(|line| {
            let columns: Vec<_> = line.split_whitespace().collect();
            (columns.len() >= 3 && columns[2].starts_with("sha256:"))
                .then(|| (columns[0].to_owned(), columns[2].to_owned()))
        })
        .collect())
}

async fn ctr_output(arguments: &[&str]) -> anyhow::Result<std::process::Output> {
    let output = tokio::time::timeout(
        NODE_TIMEOUT,
        tokio::process::Command::new("k3s")
            .args(["ctr", "-n", "k8s.io"])
            .args(arguments)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("K3s 镜像操作超时")??;
    // Registry credentials must never appear in a job error or log.
    ensure!(output.status.success(), "K3s 镜像操作失败");
    Ok(output)
}

async fn local_platform_complete(root: &str, platform: &str) -> anyhow::Result<bool> {
    let output = ctr_output(&["content", "list", "--quiet"]).await?;
    let present: std::collections::BTreeSet<_> = String::from_utf8(output.stdout)?
        .lines()
        .map(str::to_owned)
        .collect();
    let mut pending = vec![(root.to_owned(), 0)];
    while let Some((digest, depth)) = pending.pop() {
        ensure!(depth < 8, "OCI 索引嵌套过深");
        if !present.contains(&digest) {
            continue;
        }
        let output = ctr_output(&["content", "get", &digest]).await?;
        ensure!(output.stdout.len() <= 16 * 1024 * 1024, "OCI 元数据过大");
        let document: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        if let Some(manifests) = document["manifests"].as_array() {
            for child in manifests {
                if let Some(digest) = child["digest"].as_str() {
                    pending.push((digest.to_owned(), depth + 1));
                }
            }
            continue;
        }
        let Some(config) = document["config"]["digest"].as_str() else {
            continue;
        };
        if !present.contains(config) {
            continue;
        }
        let output = ctr_output(&["content", "get", config]).await?;
        ensure!(output.stdout.len() <= 16 * 1024 * 1024, "OCI 配置过大");
        let config: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let actual = format!(
            "{}/{}",
            config["os"].as_str().unwrap_or_default(),
            config["architecture"].as_str().unwrap_or_default()
        );
        let complete = document["layers"].as_array().is_some_and(|layers| {
            layers.iter().all(|layer| {
                layer["digest"].as_str().is_some_and(|value| present.contains(value))
            })
        });
        if actual == platform && complete {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn pull_missing(images: &ExportImages) -> anyhow::Result<()> {
    let mut local = local_images().await?;
    for reference in &images.images {
        for platform in &images.platforms {
            let found = local.iter()
                .find(|(name, _)| canonical_image_name(name) == canonical_image_name(reference))
                .map(|(name, digest)| (name.clone(), digest.clone()));
            let mut pull_reference = reference.clone();
            if let Some((name, digest)) = found {
                if name != *reference {
                    ctr_output(&["images", "tag", &name, reference]).await?;
                    local.insert(reference.clone(), digest.clone());
                }
                if local_platform_complete(&digest, platform).await? {
                    continue;
                }
                // A missing platform must come from the same local index, even
                // when the registry tag has moved since the native image was pulled.
                let repository = reference.split('@').next().unwrap_or(reference);
                let repository = match repository.rsplit_once(':') {
                    Some((name, tag)) if !tag.contains('/') => name,
                    _ => repository,
                };
                pull_reference = format!("{repository}@{digest}");
            }
            let mut arguments = vec![
                "images".to_owned(),
                "pull".to_owned(),
                "--platform".to_owned(),
                platform.clone(),
                "--hosts-dir".to_owned(),
                "/var/lib/rancher/k3s/agent/etc/containerd/certs.d".to_owned(),
            ];
            // Reuse the source node's K3s registry authentication, including Harbor.
            // No registry secret is sent by CIS or saved in the image API job.
            let registry_path = FsPath::new("/etc/rancher/k3s/registries.yaml");
            if registry_path.exists() {
                let registry: serde_yaml::Value = serde_yaml::from_slice(&fs::read(registry_path)?)?;
                let host = canonical_image_name(reference).0;
                let auth = &registry["configs"][host]["auth"];
                if let (Some(user), Some(password)) = (auth["username"].as_str(), auth["password"].as_str()) {
                    arguments.extend(["--user".into(), format!("{user}:{password}")]);
                }
            }
            arguments.push(pull_reference);
            ctr_output(&arguments.iter().map(String::as_str).collect::<Vec<_>>()).await
                .with_context(|| format!("无法拉取镜像 {reference}（{platform}）"))?;
            local = local_images().await?;
            let digest = local.get(reference).context("拉取后未找到镜像引用")?;
            ensure!(local_platform_complete(digest, platform).await?, "拉取后镜像平台内容仍不完整");
        }
    }
    Ok(())
}

async fn ctr_export(path: &FsPath, images: &ExportImages) -> anyhow::Result<()> {
    validate_export(images)?;
    pull_missing(images).await?;
    let mut command = tokio::process::Command::new("k3s");
    command.args(["ctr", "-n", "k8s.io", "images", "export"]);
    for platform in &images.platforms {
        command.args(["--platform", platform]);
    }
    let output = tokio::time::timeout(
        NODE_TIMEOUT,
        command
            .arg(path)
            .args(&images.images)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("镜像导出超时")?
    .context("无法执行 K3s 镜像导出")?;
    ensure!(
        output.status.success(),
        "K3s 导出失败: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

async fn run_distribution(state: AppState, mut job: Job, targets: Vec<Target>) {
    let result = distribute_bundle(&state, &mut job, targets).await;
    finish_background(&state, &mut job, result);
}

async fn distribute_bundle(
    state: &AppState,
    job: &mut Job,
    targets: Vec<Target>,
) -> Result<(), Failure> {
    job.status = Status::Running;
    phase(state, job, "verifying")?;
    let path = tar_path(state, &job.tar_path, false).map_err(|error| error.1)?;
    regular_tar(&path).map_err(|error| error.1)?;
    let bundle = read_bundle(&path).await?;
    phase(state, job, "distributing")?;
    for (index, target) in targets.iter().enumerate() {
        let result = tokio::time::timeout(
            NODE_TIMEOUT,
            distribute_node(state, job, index, target, &bundle),
        )
        .await
        .unwrap_or_else(|_| Err(Failure::new("NODE_TIMEOUT", "目标节点导入超时")));
        let node = &mut job.nodes[index];
        match result {
            Ok(already_present) => {
                node.status = if already_present {
                    "already_present"
                } else {
                    "imported"
                }
                .into();
                node.error = None;
            }
            Err(error) => {
                node.status = "failed".into();
                node.error = Some(error);
            }
        }
        job.update_node_counts();
        persist_job(state, job)?;
    }
    job.finish_distribution();
    Ok(())
}

async fn distribute_node(
    state: &AppState,
    job: &mut Job,
    index: usize,
    target: &Target,
    bundle: &Bundle,
) -> Result<bool, Failure> {
    if !target.online {
        return Err(Failure::new("NODE_OFFLINE", "目标节点离线"));
    }
    let platform = target
        .platform
        .as_deref()
        .ok_or_else(|| Failure::new("INCOMPATIBLE_PLATFORM", "无法识别目标节点平台"))?;
    let images = bundle
        .images_for(platform)
        .map_err(|error| Failure::new("INCOMPATIBLE_PLATFORM", error))?;
    let Some(address) = &target.connection else {
        job.nodes[index].status = "importing".into();
        persist_job(state, job)?;
        return import_and_confirm(state, &job.tar_path, platform, &images)
            .await
            .map_err(|error| Failure::new("IMPORT_FAILED", error));
    };
    let request = ImportImages {
        job_id: job.job_id,
        sha256: bundle.sha256.clone(),
        size_bytes: bundle.size_bytes,
        platform: platform.to_owned(),
        images,
    };
    let token = state.cluster.token.as_deref().unwrap_or_default();
    let payload =
        serde_json::to_value(request).map_err(|error| Failure::new("IMPORT_FAILED", error))?;
    let (status, response) =
        crate::cluster::http::post_json(&format!("http://{address}{IMPORT_URL}"), token, &payload)
            .await
            .map_err(|error| Failure::new("NODE_UNREACHABLE", error))?;
    if !status.is_success() {
        return Err(Failure::new(
            "IMPORT_FAILED",
            format!("目标节点返回 HTTP {status}: {response}"),
        ));
    }
    let id: Uuid = response["job_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| Failure::new("IMPORT_FAILED", "目标节点未返回导入任务 ID"))?;
    let url = format!("http://{address}/api/cluster/images/jobs/{id}");
    loop {
        let (status, response) = crate::cluster::http::get_json(&url, token)
            .await
            .map_err(|error| Failure::new("NODE_UNREACHABLE", error))?;
        if !status.is_success() {
            return Err(Failure::new(
                "IMPORT_FAILED",
                format!("查询节点进度失败: HTTP {status}"),
            ));
        }
        let progress: crate::progress::JobProgress = serde_json::from_value(response)
            .map_err(|error| Failure::new("IMPORT_FAILED", error))?;
        if progress.done {
            if let Some(error) = progress.error {
                return Err(Failure::new("IMPORT_FAILED", error));
            }
            let already_present = progress.message == "already_present";
            if !already_present {
                let node = &mut job.nodes[index];
                node.received_bytes = Some(bundle.size_bytes);
                node.total_bytes = Some(bundle.size_bytes);
            }
            return Ok(already_present);
        }
        let previous = &job.nodes[index];
        let (status, received, total) = match progress.phase.as_str() {
            "download" => (
                "downloading",
                Some(progress.current),
                Some(bundle.size_bytes),
            ),
            "verify" => (
                "verifying",
                Some(bundle.size_bytes),
                Some(bundle.size_bytes),
            ),
            "import" => (
                "importing",
                Some(bundle.size_bytes),
                Some(bundle.size_bytes),
            ),
            _ => ("queued", None, None),
        };
        if previous.status != status || previous.received_bytes != received {
            let node = &mut job.nodes[index];
            node.status = status.into();
            node.received_bytes = received;
            node.total_bytes = total;
            persist_job(state, job)?;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

pub(super) fn cluster_routes() -> Router<AppState> {
    Router::new()
        .route(EXPORT_URL, post(export_on_worker))
        .route(IMPORT_URL, post(import_on_worker))
        .route(
            "/api/cluster/images/bundles/archive/{id}",
            get(distribution_archive),
        )
        .layer(DefaultBodyLimit::max(1024 * 1024))
}

async fn export_on_worker(
    State(state): State<AppState>,
    Json(images): Json<ExportImages>,
) -> Result<Response, AppError> {
    if state.cluster.role != Role::Worker {
        return Err(AppError::conflict("此接口用于工作节点导出"));
    }
    validate_export(&images).map_err(|error| AppError::bad(error.to_string()))?;
    let temporary =
        StagedFile::on_image_disk(&state, format!(".export-{}.part", Uuid::new_v4())).await?;
    let _guard = state.image_runtime_import_lock.lock().await;
    ctr_export(&temporary.0, &images).await?;
    let file = tokio::fs::File::open(&temporary.0).await?;
    archive_response(file).await
}

async fn distribution_archive(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let job = find_job(&state, id)?
        .filter(|job| job.operation == "distribute" && job.status == Status::Running)
        .ok_or_else(|| ApiError::missing("JOB_NOT_FOUND", "分发任务不存在或已结束"))?;
    let path = tar_path(&state, &job.tar_path, false)?;
    regular_tar(&path)?;
    Ok(archive_response(tokio::fs::File::open(path).await?).await?)
}

async fn import_on_worker(
    State(state): State<AppState>,
    Json(request): Json<ImportImages>,
) -> Result<Json<ImportStarted>, AppError> {
    if state.cluster.role != Role::Worker {
        return Err(AppError::conflict("此接口用于工作节点导入"));
    }
    if !hex_digest(&request.sha256)
        || request.images.is_empty()
        || request.size_bytes == 0
        || local_platform().as_deref() != Some(request.platform.as_str())
        || !request.images.iter().all(|(name, digest)| {
            valid_image_reference(name) && digest.strip_prefix("sha256:").is_some_and(hex_digest)
        })
    {
        return Err(AppError::bad("导入请求的摘要、镜像清单或目标平台无效"));
    }
    let master = state
        .master_url
        .lock()
        .map_err(|_| AppError::internal("master URL lock"))?
        .clone()
        .ok_or_else(|| AppError::conflict("工作节点尚未连接主节点"))?;
    let url = format!(
        "{}{ARCHIVE_URL}/{}",
        master.trim_end_matches('/'),
        request.job_id
    );
    let inner_job = state.jobs.create();
    let id = inner_job.id.clone();
    tokio::spawn(async move {
        let result = tokio::time::timeout(
            NODE_TIMEOUT,
            import_worker_archive(&state, &id, &url, request),
        )
        .await;
        match result {
            Ok(Ok(skipped)) => state.jobs.finish_ok(
                &id,
                if skipped {
                    "already_present"
                } else {
                    "imported"
                },
            ),
            Ok(Err(error)) => state.jobs.finish_err(&id, &error.to_string()),
            Err(_) => state.jobs.finish_err(&id, "目标节点下载或导入超时"),
        }
    });
    Ok(Json(ImportStarted {
        job_id: inner_job.id,
    }))
}

async fn import_worker_archive(
    state: &AppState,
    id: &str,
    url: &str,
    request: ImportImages,
) -> anyhow::Result<bool> {
    if runtime_matches(&request.images).await? {
        return Ok(true);
    }
    let temporary = StagedFile::on_image_disk(state, format!(".import-{id}.part")).await?;
    let token = state.cluster.token.as_deref().unwrap_or_default();
    download_to(
        url,
        token,
        &temporary.0,
        Some((state.jobs.clone(), id.to_owned())),
    )
    .await?;
    state.jobs.set(id, "verify", "校验下载的 TAR", 0, 0);
    let bundle = read_bundle(&temporary.0)
        .await
        .map_err(|error| anyhow!(error.message))?;
    ensure!(
        bundle.size_bytes == request.size_bytes && bundle.sha256 == request.sha256,
        "镜像 TAR 摘要或大小不一致"
    );
    ensure!(
        bundle.images_for(&request.platform)? == request.images,
        "镜像 TAR 清单不一致"
    );
    state.jobs.set(id, "import", "导入 K3s 镜像", 0, 0);
    import_and_confirm(state, &temporary.0, &request.platform, &request.images).await
}

async fn runtime_matches(images: &ImageDigests) -> anyhow::Result<bool> {
    let report = runtime_image_report().await?;
    let rows = report["images"].as_array().context("K3s 未返回镜像清单")?;
    Ok(images.iter().all(|(reference, digest)| {
        rows.iter().any(|row| {
            row["id"].as_str() == Some(digest)
                && ["repoTags", "repoDigests"].iter().any(|field| {
                    row[*field].as_array().is_some_and(|names| {
                        names
                            .iter()
                            .filter_map(serde_json::Value::as_str)
                            .any(|name| {
                                name == reference
                                    || canonical_image_name(name) == canonical_image_name(reference)
                            })
                    })
                })
        })
    }))
}

fn canonical_image_name(name: &str) -> (&str, &str, &str) {
    let (registry, repository) = match name.split_once('/') {
        Some((first, rest)) if first.contains(['.', ':']) || first == "localhost" => (first, rest),
        _ => ("docker.io", name),
    };
    let registry = if registry == "index.docker.io" {
        "docker.io"
    } else {
        registry
    };
    let default_namespace = if registry == "docker.io" {
        "library"
    } else {
        ""
    };
    let (namespace, image) = repository
        .rsplit_once('/')
        .unwrap_or((default_namespace, repository));
    (registry, namespace, image)
}

async fn import_and_confirm(
    state: &AppState,
    path: &FsPath,
    platform: &str,
    images: &ImageDigests,
) -> anyhow::Result<bool> {
    let _guard = state.image_runtime_import_lock.lock().await;
    if runtime_matches(images).await? {
        return Ok(true);
    }
    import_tar(path, Some(platform)).await?;
    ensure!(
        runtime_matches(images).await?,
        "K3s 运行时未确认所有预期镜像引用与摘要"
    );
    Ok(false)
}
