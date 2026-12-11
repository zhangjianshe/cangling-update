//! k3s/containerd 离线镜像包管理与集群分发。

use crate::cluster::{Role, TOKEN_HEADER};
use crate::error::AppError;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Multipart, Path, Query, State};
use axum::http::{header, HeaderValue};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path as FsPath, PathBuf};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

#[path = "images_api.rs"]
mod v1;
#[path = "images_bundle.rs"]
mod bundle;
#[path = "images_managed.rs"]
mod managed;
pub use managed::routes as managed_routes;
pub use v1::recover_image_api_jobs;

#[derive(Debug, Deserialize, Default)]
struct DirectoryQuery {
    directory: Option<String>,
}

#[derive(Debug, Serialize)]
struct ImagePackage {
    name: String,
    size: u64,
    modified: Option<String>,
}

#[derive(Debug, Serialize)]
struct NodeImages {
    node_id: String,
    node_name: String,
    address: String,
    status: String,
    images: Vec<InstalledImage>,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstalledImage {
    name: String,
    size: u64,
}

#[derive(Debug, Serialize)]
struct ImageOverview {
    directory: String,
    packages: Vec<ImagePackage>,
    nodes: Vec<NodeImages>,
    role: String,
    active_job: Option<crate::progress::JobProgress>,
}

#[derive(Debug, Deserialize)]
struct ImportRequest {
    directory: Option<String>,
    filename: String,
    #[serde(default)]
    node_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct WorkerImportRequest {
    filename: String,
    source_url: String,
}

fn hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_image_reference(value: &str) -> bool {
    !value.starts_with('-')
        && value.len() <= 512
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-/:@".contains(&byte))
        && value.rsplit('/').next().is_some_and(|part| {
            part.split_once(':').is_some_and(|(name, tag)| !name.is_empty() && !tag.is_empty())
        })
}

#[derive(Debug, Deserialize)]
struct DeleteRequest {
    filenames: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct NodeImageDeleteRequest {
    images: Vec<String>,
    #[serde(default)]
    node_ids: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct WorkerImageDeleteRequest {
    images: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ImportStarted {
    job_id: String,
}

const CANGLING_APP_IMAGE_DIR: &str = "apps/base-images/linux";

pub fn console_routes() -> Router<AppState> {
    Router::new()
        .merge(managed::token_routes())
        .route("/api/images", get(overview))
        .route("/api/images/active-job", get(console_active_job))
        .route("/api/images/upload", post(upload))
        .route("/api/images/packages", delete(delete_packages))
        .route("/api/images/node-images", delete(start_node_image_delete))
        .route("/api/images/import", post(start_import))
        .route(
            "/api/cangling/apps/images/import",
            post(start_cangling_app_image_import),
        )
}

async fn start_cangling_app_image_import(
    State(state): State<AppState>,
) -> Result<Json<ImportStarted>, AppError> {
    let repo = state.paths.exe_dir.join("cangling-repo");
    let root = repo.join(CANGLING_APP_IMAGE_DIR);
    if !root.is_dir() {
        return Err(AppError::not_found(format!(
            "未找到苍灵应用离线镜像目录：{}",
            root.display()
        )));
    }
    let targets = target_nodes_with_arch(&state)?;
    if targets.is_empty() {
        return Err(AppError::bad("没有可导入镜像的在线节点"));
    }
    let mut plans = Vec::new();
    for (id, name, arch) in targets {
        let directory = app_image_directory(&repo, &arch)?;
        let packages = package_names(&directory).await?;
        if packages.is_empty() {
            return Err(AppError::not_found(format!(
                "节点 {name} 需要 {arch} 镜像，但目录 {} 中没有镜像包",
                directory.display()
            )));
        }
        plans.push((id, name, arch, directory, packages));
    }
    let job = state.jobs.create();
    let job_id = job.id.clone();
    state
        .jobs
        .set(&job_id, "pending", "等待导入苍灵应用镜像", 0, 0);
    set_active_image_job(&state, &job_id);
    let run_state = state.clone();
    tokio::spawn(async move {
        let _guard = run_state.image_import_lock.lock().await;
        let total = plans.iter().map(|plan| plan.4.len()).sum::<usize>() as u64;
        let mut completed = 0u64;
        let mut skipped_packages = 0u64;
        for (id, name, arch, directory, packages) in plans {
            for filename in packages {
                run_state.jobs.set(
                    &job_id,
                    "import-app-images",
                    &format!("正在向 {name} 导入 {filename}（{arch}）"),
                    completed,
                    total,
                );
                let skipped = match import_cluster(
                    &run_state,
                    &directory,
                    &filename,
                    std::slice::from_ref(&id),
                    &job_id,
                    false,
                )
                .await
                {
                    Ok(skipped) => skipped,
                    Err(error) => {
                        run_state.jobs.finish_err(&job_id, &error.to_string());
                        clear_active_image_job(&run_state, &job_id);
                        return;
                    }
                };
                if skipped {
                    skipped_packages += 1;
                }
                completed += 1;
                run_state.jobs.set(
                    &job_id,
                    "import-app-images",
                    &format!(
                        "{name} {} {filename}",
                        if skipped {
                            "镜像已存在，跳过"
                        } else {
                            "已导入"
                        }
                    ),
                    completed,
                    total,
                );
            }
        }
        run_state.jobs.finish_ok(
            &job_id,
            &format!(
                "苍灵应用镜像处理完成：导入 {} 项，已存在并跳过 {skipped_packages} 项",
                total - skipped_packages
            ),
        );
        clear_active_image_job(&run_state, &job_id);
    });
    Ok(Json(ImportStarted { job_id: job.id }))
}

async fn package_names(directory: &FsPath) -> Result<Vec<String>, AppError> {
    let mut packages = scan_packages(directory)
        .await?
        .into_iter()
        .map(|package| package.name)
        .collect::<Vec<_>>();
    if let Some(arch) = directory.file_name().and_then(|name| name.to_str()) {
        for project in ["cangling-broker", "cangling-map", "cangling-tile"] {
            let stable = format!("{project}-linux-{arch}.tar.gz");
            if packages.contains(&stable) {
                packages.retain(|name| {
                    let version = name.strip_prefix(&format!("{project}-")).unwrap_or("");
                    let version = version.strip_prefix('v').unwrap_or(version);
                    !(version.starts_with(|c: char| c.is_ascii_digit())
                        && name.ends_with(&format!("-linux-{arch}.tar.gz")))
                });
            }
        }
    }
    packages.sort();
    Ok(packages)
}

fn app_image_directory(repo: &FsPath, raw_arch: &str) -> Result<PathBuf, AppError> {
    let arch = normalize_arch(raw_arch)
        .ok_or_else(|| AppError::bad(format!("不支持的 CPU 架构：{raw_arch}")))?;
    Ok(repo.join(CANGLING_APP_IMAGE_DIR).join(arch))
}

fn default_image_directory(exe_dir: &FsPath, configured: &FsPath) -> Result<PathBuf, AppError> {
    if configured != FsPath::new("/opt/cangling/images") {
        return Ok(configured.to_path_buf());
    }
    app_image_directory(&exe_dir.join("cangling-repo"), std::env::consts::ARCH)
}

fn normalize_arch(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" | "x64" => Some("amd64"),
        "aarch64" | "arm64" => Some("arm64"),
        _ => None,
    }
}

fn target_nodes_with_arch(state: &AppState) -> Result<Vec<(String, String, String)>, AppError> {
    if state.cluster.role == Role::Standalone {
        let arch = normalize_arch(std::env::consts::ARCH).ok_or_else(|| {
            AppError::bad(format!("不支持的本机架构：{}", std::env::consts::ARCH))
        })?;
        return Ok(vec![("local".into(), "本机".into(), arch.into())]);
    }
    if state.cluster.role != Role::Master {
        return Err(AppError::bad("请在主节点导入苍灵应用镜像"));
    }
    let conn = state.db.lock().map_err(|_| AppError::internal("db lock"))?;
    let mut stmt =
        conn.prepare("SELECT id,name,last_seen,info_json FROM cluster_nodes ORDER BY name")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut targets = Vec::new();
    for row in rows {
        let (id, name, last_seen, info_json) = row?;
        if !is_online(&last_seen) {
            continue;
        }
        let raw_arch = serde_json::from_str::<serde_json::Value>(&info_json)
            .ok()
            .and_then(|value| {
                value
                    .pointer("/cpu/arch")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let arch = normalize_arch(&raw_arch)
            .ok_or_else(|| AppError::bad(format!("无法识别节点 {name} 的 CPU 架构：{raw_arch}")))?;
        targets.push((id, name, arch.into()));
    }
    Ok(targets)
}

async fn console_active_job(
    State(state): State<AppState>,
) -> Json<Option<crate::progress::JobProgress>> {
    Json(active_image_job(&state))
}

pub fn cluster_routes() -> Router<AppState> {
    Router::new()
        .merge(v1::cluster_routes())
        .route("/api/cluster/images", get(worker_images))
        .route("/api/cluster/images/import", post(worker_import))
        .route("/api/cluster/images/delete", post(worker_image_delete))
        .route("/api/cluster/images/jobs/{id}", get(worker_job))
        .route(
            "/api/cluster/images/archive/{filename}",
            get(download_archive),
        )
}

fn selected_dir(state: &AppState, raw: Option<&str>) -> Result<PathBuf, AppError> {
    let path = match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => default_image_directory(&state.paths.exe_dir, &state.images_dir)?,
    };
    if !path.is_absolute() {
        return Err(AppError::bad("镜像目录必须是绝对路径"));
    }
    Ok(path)
}

fn archive_name(raw: &str) -> Result<String, AppError> {
    let name = raw.trim();
    let valid = !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && (name.ends_with(".tar") || name.ends_with(".tar.gz") || name.ends_with(".tgz"));
    valid
        .then(|| name.to_string())
        .ok_or_else(|| AppError::bad("只允许 tar、tar.gz 或 tgz 镜像包"))
}

async fn scan_packages(dir: &FsPath) -> Result<Vec<ImagePackage>, AppError> {
    tokio::fs::create_dir_all(dir).await?;
    let mut rd = tokio::fs::read_dir(dir).await?;
    let mut out = Vec::new();
    while let Some(entry) = rd.next_entry().await? {
        let name = entry.file_name().to_string_lossy().to_string();
        if archive_name(&name).is_err() {
            continue;
        }
        let meta = entry.metadata().await?;
        if !meta.is_file() {
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .map(chrono::DateTime::<chrono::Utc>::from)
            .map(|v| v.to_rfc3339());
        out.push(ImagePackage {
            name,
            size: meta.len(),
            modified,
        });
    }
    out.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(out)
}

async fn installed_images() -> Result<Vec<InstalledImage>, AppError> {
    let output = tokio::process::Command::new("k3s")
        .args(["ctr", "images", "list"])
        .output()
        .await
        .map_err(|e| AppError::internal(format!("执行 k3s 失败: {e}")))?;
    if !output.status.success() {
        return Err(AppError::internal(format!(
            "读取 k3s 镜像失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(parse_image_list(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_image_list(output: &str) -> Vec<InstalledImage> {
    let mut images = std::collections::BTreeMap::new();
    for line in output.lines().map(str::trim) {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 5 || fields[0] == "REF" || !visible_image(fields[0]) {
            continue;
        }
        let size = parse_image_size(fields[3], fields[4]).unwrap_or(0);
        images.insert(fields[0].to_string(), size);
    }
    images
        .into_iter()
        .map(|(name, size)| InstalledImage { name, size })
        .collect()
}

fn parse_image_size(value: &str, unit: &str) -> Option<u64> {
    let value = value.parse::<f64>().ok()?;
    let factor = match unit.to_ascii_lowercase().as_str() {
        "b" => 1f64,
        "kib" => 1024f64,
        "mib" => 1024f64.powi(2),
        "gib" => 1024f64.powi(3),
        "kb" => 1000f64,
        "mb" => 1000f64.powi(2),
        "gb" => 1000f64.powi(3),
        _ => return None,
    };
    Some((value * factor).round() as u64)
}

fn visible_image(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with("sha256:")
        && !name.starts_with("docker.io/rancher/")
        && !name.starts_with("docker.io.rancher/")
}

async fn overview(
    State(state): State<AppState>,
    Query(q): Query<DirectoryQuery>,
) -> Result<Json<ImageOverview>, AppError> {
    let dir = selected_dir(&state, q.directory.as_deref())?;
    let packages = scan_packages(&dir).await?;
    let nodes = collect_nodes(&state).await?;
    Ok(Json(ImageOverview {
        directory: dir.display().to_string(),
        packages,
        nodes,
        role: state.cluster.role.as_str().into(),
        active_job: active_image_job(&state),
    }))
}

fn active_image_job(state: &AppState) -> Option<crate::progress::JobProgress> {
    let id = state.active_image_job.lock().ok()?.clone()?;
    state.jobs.get(&id).filter(|job| !job.done)
}

fn set_active_image_job(state: &AppState, id: &str) {
    if let Ok(mut active) = state.active_image_job.lock() {
        *active = Some(id.to_string());
    }
}

fn clear_active_image_job(state: &AppState, id: &str) {
    if let Ok(mut active) = state.active_image_job.lock() {
        if active.as_deref() == Some(id) {
            *active = None;
        }
    }
}

fn is_online(last_seen: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(last_seen)
        .ok()
        .map(|t| {
            chrono::Utc::now()
                .signed_duration_since(t.with_timezone(&chrono::Utc))
                .num_seconds()
                < crate::cluster::OFFLINE_AFTER_SECS as i64
        })
        .unwrap_or(false)
}

async fn collect_nodes(state: &AppState) -> Result<Vec<NodeImages>, AppError> {
    let rows = {
        let conn = state.db.lock().map_err(|_| AppError::internal("db lock"))?;
        let mut stmt =
            conn.prepare("SELECT id,name,addr,role,last_seen FROM cluster_nodes ORDER BY name")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    if rows.is_empty() || state.cluster.role == Role::Standalone {
        return Ok(vec![local_node(
            "local",
            "本机",
            "localhost",
            installed_images().await,
        )]);
    }
    let self_id = crate::cluster::load_or_create_node_id(&state.paths);
    let token = state.cluster.token.clone().unwrap_or_default();
    let mut out = Vec::new();
    for (id, name, addr, _role, last_seen) in rows {
        if !is_online(&last_seen) {
            out.push(NodeImages {
                node_id: id,
                node_name: name,
                address: addr,
                status: "offline".into(),
                images: vec![],
                error: None,
            });
        } else if id == self_id {
            out.push(local_node(&id, &name, &addr, installed_images().await));
        } else {
            let url = format!("http://{addr}/api/cluster/images");
            match crate::cluster::http::get_json(&url, &token).await {
                Ok((status, json)) if status.is_success() => out.push(NodeImages {
                    node_id: id,
                    node_name: name,
                    address: addr,
                    status: "online".into(),
                    images: parse_remote_images(json),
                    error: None,
                }),
                Ok((status, json)) => out.push(NodeImages {
                    node_id: id,
                    node_name: name,
                    address: addr,
                    status: "error".into(),
                    images: vec![],
                    error: Some(format!("HTTP {status}: {json}")),
                }),
                Err(e) => out.push(NodeImages {
                    node_id: id,
                    node_name: name,
                    address: addr,
                    status: "error".into(),
                    images: vec![],
                    error: Some(e.to_string()),
                }),
            }
        }
    }
    Ok(out)
}

fn local_node(
    id: &str,
    name: &str,
    addr: &str,
    result: Result<Vec<InstalledImage>, AppError>,
) -> NodeImages {
    match result {
        Ok(images) => NodeImages {
            node_id: id.into(),
            node_name: name.into(),
            address: addr.into(),
            status: "online".into(),
            images,
            error: None,
        },
        Err(e) => NodeImages {
            node_id: id.into(),
            node_name: name.into(),
            address: addr.into(),
            status: "error".into(),
            images: vec![],
            error: Some(e.to_string()),
        },
    }
}

fn parse_remote_images(value: serde_json::Value) -> Vec<InstalledImage> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            if let Some(name) = item.as_str() {
                return Some(InstalledImage {
                    name: name.to_string(),
                    size: 0,
                });
            }
            serde_json::from_value(item.clone()).ok()
        })
        .collect()
}

async fn upload(
    State(state): State<AppState>,
    Query(q): Query<DirectoryQuery>,
    mut multipart: Multipart,
) -> Result<Json<ImagePackage>, AppError> {
    let dir = selected_dir(&state, q.directory.as_deref())?;
    tokio::fs::create_dir_all(&dir).await?;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::bad(e.to_string()))?
    {
        let Some(raw) = field.file_name() else {
            continue;
        };
        let name = archive_name(raw)?;
        let temp = dir.join(format!(".{name}.{}.part", Uuid::new_v4()));
        let target = dir.join(&name);
        let write_result: Result<(), AppError> = async {
            let mut file = tokio::fs::File::create(&temp).await?;
            while let Some(chunk) = field
                .chunk()
                .await
                .map_err(|e| AppError::bad(e.to_string()))?
            {
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            Ok(())
        }
        .await;
        if let Err(err) = write_result {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(err);
        }
        tokio::fs::rename(temp, &target).await?;
        let size = tokio::fs::metadata(target).await?.len();
        return Ok(Json(ImagePackage {
            name,
            size,
            modified: None,
        }));
    }
    Err(AppError::bad("没有收到镜像包文件"))
}

async fn delete_packages(
    State(state): State<AppState>,
    Query(q): Query<DirectoryQuery>,
    Json(body): Json<DeleteRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    if body.filenames.is_empty() {
        return Err(AppError::bad("请选择要删除的镜像包"));
    }
    let dir = selected_dir(&state, q.directory.as_deref())?;
    let names = body
        .filenames
        .iter()
        .map(|name| archive_name(name))
        .collect::<Result<Vec<_>, _>>()?;
    let mut deleted = 0usize;
    for name in names {
        match tokio::fs::remove_file(dir.join(name)).await {
            Ok(()) => deleted += 1,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(AppError::internal(format!("删除镜像包失败: {err}"))),
        }
    }
    Ok(Json(serde_json::json!({ "deleted": deleted })))
}

async fn start_import(
    State(state): State<AppState>,
    Json(body): Json<ImportRequest>,
) -> Result<Json<ImportStarted>, AppError> {
    let dir = selected_dir(&state, body.directory.as_deref())?;
    let filename = archive_name(&body.filename)?;
    if !dir.join(&filename).is_file() {
        return Err(AppError::not_found("镜像包不存在"));
    }
    let job = queue_import(state, dir, filename, body.node_ids, false);
    Ok(Json(ImportStarted { job_id: job.id }))
}

fn queue_import(
    state: AppState,
    dir: PathBuf,
    filename: String,
    node_ids: Vec<String>,
    automatic: bool,
) -> crate::progress::JobProgress {
    let job = state.jobs.create();
    let job_id = job.id.clone();
    state.jobs.set(
        &job_id,
        "pending",
        if automatic {
            "发现新镜像包，等待自动部署"
        } else {
            "等待导入镜像包"
        },
        0,
        0,
    );
    tokio::spawn(async move {
        let _guard = state.image_import_lock.lock().await;
        set_active_image_job(&state, &job_id);
        if automatic {
            state
                .jobs
                .set(&job_id, "import", &format!("自动部署 {filename}"), 0, 0);
        }
        if let Err(err) = import_cluster(&state, &dir, &filename, &node_ids, &job_id, true).await {
            state.jobs.finish_err(&job_id, &err.to_string());
        }
        clear_active_image_job(&state, &job_id);
    });
    job
}

pub(crate) type ImagePackageSignature = (u64, Option<std::time::SystemTime>);

async fn publish_image_api_archive(
    state: &AppState,
    temporary: &FsPath,
    target: &FsPath,
) -> io::Result<()> {
    let watched = tokio::fs::canonicalize(&state.images_dir).await.ok();
    if watched.as_deref() != target.parent() {
        return tokio::fs::hard_link(temporary, target).await;
    }

    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "无效的镜像包文件名"))?;
    let metadata = tokio::fs::metadata(temporary).await?;
    let mut exports = state.watched_image_api_exports.lock().await;
    // Keep publication and registration together so the monitor cannot queue an API export.
    tokio::fs::hard_link(temporary, target).await?;
    exports.insert(name.to_owned(), (metadata.len(), metadata.modified().ok()));
    Ok(())
}

/// Monitor the configured image directory. Existing files form the startup
/// baseline; a new/changed archive must remain unchanged for one poll before
/// it is queued, so files copied into the directory are never imported halfway.
pub async fn monitor(state: AppState) {
    let dir = state.images_dir.clone();
    let mut baseline = package_signatures(&dir).await.unwrap_or_default();
    let mut candidates: std::collections::HashMap<String, ImagePackageSignature> =
        std::collections::HashMap::new();
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let (current, exports) = {
            let mut exports = state.watched_image_api_exports.lock().await;
            let Ok(current) = package_signatures(&dir).await else {
                continue;
            };
            (current, std::mem::take(&mut *exports))
        };
        baseline.retain(|name, _| current.contains_key(name));
        candidates.retain(|name, _| current.contains_key(name));
        for (name, signature) in &current {
            if exports.get(name) == Some(signature) {
                baseline.insert(name.clone(), *signature);
                candidates.remove(name);
                continue;
            }
            if baseline.get(name) == Some(signature) {
                candidates.remove(name);
                continue;
            }
            if candidates.get(name) == Some(signature) {
                baseline.insert(name.clone(), *signature);
                candidates.remove(name);
                tracing::info!(file = %name, "检测到稳定的新镜像包，开始自动部署");
                queue_import(state.clone(), dir.clone(), name.clone(), Vec::new(), true);
            } else {
                candidates.insert(name.clone(), *signature);
            }
        }
    }
}

async fn package_signatures(
    dir: &FsPath,
) -> io::Result<std::collections::HashMap<String, ImagePackageSignature>> {
    tokio::fs::create_dir_all(dir).await?;
    let mut entries = tokio::fs::read_dir(dir).await?;
    let mut out = std::collections::HashMap::new();
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().to_string();
        if archive_name(&name).is_err() {
            continue;
        }
        let meta = entry.metadata().await?;
        if meta.is_file() {
            out.insert(name, (meta.len(), meta.modified().ok()));
        }
    }
    Ok(out)
}

async fn start_node_image_delete(
    State(state): State<AppState>,
    Json(body): Json<NodeImageDeleteRequest>,
) -> Result<Json<ImportStarted>, AppError> {
    let images = validate_image_refs(&body.images)?;
    if body.node_ids.is_empty() {
        return Err(AppError::bad("请选择目标节点"));
    }
    let job = state.jobs.create();
    let job_id = job.id.clone();
    let run_state = state.clone();
    tokio::spawn(async move {
        if let Err(err) = delete_cluster_images(&run_state, &images, &body.node_ids, &job_id).await
        {
            run_state.jobs.finish_err(&job_id, &err.to_string());
        }
    });
    Ok(Json(ImportStarted { job_id: job.id }))
}

fn validate_image_refs(images: &[String]) -> Result<Vec<String>, AppError> {
    if images.is_empty() {
        return Err(AppError::bad("请选择要删除的节点镜像"));
    }
    images
        .iter()
        .map(|raw| {
            let image = raw.trim();
            if image.is_empty()
                || image.starts_with('-')
                || image.chars().any(char::is_whitespace)
                || image.chars().any(char::is_control)
            {
                return Err(AppError::bad(format!("无效的镜像名称: {raw}")));
            }
            Ok(image.to_string())
        })
        .collect()
}

async fn delete_cluster_images(
    state: &AppState,
    images: &[String],
    selected: &[String],
    job_id: &str,
) -> Result<(), AppError> {
    let targets = target_nodes(state, selected)?;
    if targets.is_empty() {
        return Err(AppError::bad("没有可操作的在线节点"));
    }
    let total = targets.len() as u64;
    let self_id = crate::cluster::load_or_create_node_id(&state.paths);
    let token = state.cluster.token.as_deref().unwrap_or("");
    for (index, (id, name, addr)) in targets.into_iter().enumerate() {
        state.jobs.set(
            job_id,
            "delete-images",
            &format!("正在删除 {name} 上的所选镜像"),
            index as u64,
            total,
        );
        if id == self_id || state.cluster.role == Role::Standalone {
            remove_images(images).await?;
        } else {
            let url = format!("http://{addr}/api/cluster/images/delete");
            let request = WorkerImageDeleteRequest {
                images: images.to_vec(),
            };
            let (status, json) = crate::cluster::http::post_json(
                &url,
                token,
                &serde_json::to_value(request).map_err(|e| AppError::internal(e.to_string()))?,
            )
            .await
            .map_err(AppError::from)?;
            if !status.is_success() {
                return Err(AppError::internal(format!(
                    "节点 {name} 删除镜像失败: HTTP {status} {json}"
                )));
            }
        }
        state.jobs.set(
            job_id,
            "delete-images",
            &format!("{name} 删除完成"),
            index as u64 + 1,
            total,
        );
    }
    state.jobs.finish_ok(job_id, "已从所选节点删除镜像");
    Ok(())
}

fn target_nodes(
    state: &AppState,
    selected: &[String],
) -> Result<Vec<(String, String, String)>, AppError> {
    if state.cluster.role == Role::Standalone {
        return Ok(vec![("local".into(), "本机".into(), "localhost".into())]);
    }
    if state.cluster.role != Role::Master {
        return Err(AppError::bad("请在主节点执行集群镜像操作"));
    }
    let conn = state.db.lock().map_err(|_| AppError::internal("db lock"))?;
    let mut stmt =
        conn.prepare("SELECT id,name,addr,last_seen FROM cluster_nodes ORDER BY name")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, name, addr, last) = row?;
        if is_online(&last) && (selected.is_empty() || selected.contains(&id)) {
            out.push((id, name, addr));
        }
    }
    Ok(out)
}

fn master_addr(state: &AppState) -> Result<String, AppError> {
    let conn = state.db.lock().map_err(|_| AppError::internal("db lock"))?;
    conn.query_row(
        "SELECT addr FROM cluster_nodes WHERE role='master' ORDER BY last_seen DESC LIMIT 1",
        [],
        |r| r.get(0),
    )
    .map_err(|_| AppError::internal("无法确定主节点地址"))
}

fn query_escape(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

async fn import_cluster(
    state: &AppState,
    dir: &FsPath,
    filename: &str,
    selected: &[String],
    job_id: &str,
    finish_job: bool,
) -> Result<bool, AppError> {
    let targets = target_nodes(state, selected)?;
    if targets.is_empty() {
        return Err(AppError::bad("没有可导入的在线节点"));
    }
    let total = targets.len() as u64;
    let self_id = crate::cluster::load_or_create_node_id(&state.paths);
    let token = state.cluster.token.as_deref().unwrap_or("");
    let master = master_addr(state).unwrap_or_else(|_| format!("127.0.0.1:{}", state.port));
    let mut skipped = 0u64;
    for (idx, (id, name, addr)) in targets.into_iter().enumerate() {
        if finish_job {
            state.jobs.set(
                job_id,
                "import",
                &format!("正在向 {name} 导入 {filename}"),
                idx as u64,
                total,
            );
        }
        if id == self_id || state.cluster.role == Role::Standalone {
            if import_file(state, &dir.join(filename)).await? {
                skipped += 1;
            }
        } else {
            let source_url = format!(
                "http://{master}/api/cluster/images/archive/{}?directory={}",
                query_escape(filename),
                query_escape(&dir.display().to_string())
            );
            let body = serde_json::json!({"filename":filename,"source_url":source_url});
            let url = format!("http://{addr}/api/cluster/images/import");
            let (status, json) = crate::cluster::http::post_json(&url, token, &body)
                .await
                .map_err(AppError::from)?;
            if !status.is_success() {
                return Err(AppError::internal(format!(
                    "节点 {name} 导入失败: HTTP {status} {json}"
                )));
            }
            let Some(worker_job_id) = json.get("job_id").and_then(|value| value.as_str()) else {
                // 兼容尚未升级的节点：旧接口会同步完成导入并返回 {"ok":true}。
                if json.get("ok").and_then(|value| value.as_bool()) == Some(true) {
                    continue;
                }
                return Err(AppError::internal(format!(
                    "节点 {name} 未返回导入任务编号"
                )));
            };
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let progress_url = format!("http://{addr}/api/cluster/images/jobs/{worker_job_id}");
                let (status, json) = crate::cluster::http::get_json(&progress_url, token)
                    .await
                    .map_err(AppError::from)?;
                if !status.is_success() {
                    return Err(AppError::internal(format!(
                        "读取节点 {name} 传输进度失败: HTTP {status} {json}"
                    )));
                }
                let progress: crate::progress::JobProgress =
                    serde_json::from_value(json).map_err(|e| {
                        AppError::internal(format!("解析节点 {name} 传输进度失败: {e}"))
                    })?;
                if finish_job {
                    state.jobs.set(
                        job_id,
                        "image-transfer",
                        &format!("{name}: {}", progress.message),
                        progress.current,
                        progress.total,
                    );
                }
                if progress.done {
                    if let Some(error) = progress.error {
                        return Err(AppError::internal(format!("节点 {name} 导入失败: {error}")));
                    }
                    if progress.message.starts_with("已跳过") {
                        skipped += 1;
                    }
                    break;
                }
            }
        }
        if finish_job {
            state.jobs.set(
                job_id,
                "import",
                &format!("{name} 导入完成"),
                idx as u64 + 1,
                total,
            );
        }
    }
    if finish_job {
        state.jobs.finish_ok(
            job_id,
            &format!(
                "{filename} 处理完成：导入 {} 个节点，已存在并跳过 {skipped} 个节点",
                total - skipped
            ),
        );
    }
    Ok(skipped == total)
}

async fn worker_images() -> Result<Json<Vec<InstalledImage>>, AppError> {
    Ok(Json(installed_images().await?))
}

async fn worker_image_delete(
    Json(body): Json<WorkerImageDeleteRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let images = validate_image_refs(&body.images)?;
    remove_images(&images).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn remove_images(images: &[String]) -> Result<(), AppError> {
    let installed: std::collections::HashSet<_> = installed_images()
        .await?
        .into_iter()
        .map(|image| image.name)
        .collect();
    for image in images {
        if !installed.contains(image) {
            continue;
        }
        let output = tokio::process::Command::new("k3s")
            .args(["ctr", "images", "remove"])
            .arg(image)
            .output()
            .await
            .map_err(|e| AppError::internal(format!("执行 k3s 失败: {e}")))?;
        if !output.status.success() {
            return Err(AppError::internal(format!(
                "删除镜像 {image} 失败: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }
    Ok(())
}

async fn worker_import(
    State(state): State<AppState>,
    Json(body): Json<WorkerImportRequest>,
) -> Result<Json<ImportStarted>, AppError> {
    let filename = archive_name(&body.filename)?;
    let dir = state.images_dir.clone();
    tokio::fs::create_dir_all(&dir).await?;
    let target = dir.join(&filename);
    let temp = dir.join(format!(".{filename}.{}.part", Uuid::new_v4()));
    let token = state.cluster.token.clone().unwrap_or_default();
    let job = state.jobs.create();
    let job_id = job.id.clone();
    let run_state = state.clone();
    tokio::spawn(async move {
        let result: Result<bool, AppError> = async {
            download_to(
                &body.source_url,
                &token,
                &temp,
                Some((run_state.jobs.clone(), job_id.clone())),
            )
            .await?;
            tokio::fs::rename(&temp, &target).await?;
            run_state.jobs.set(
                &job_id,
                "import",
                &format!("传输完成，正在导入 {filename}"),
                0,
                0,
            );
            import_file(&run_state, &target).await
        }
        .await;
        match result {
            Ok(skipped) => run_state.jobs.finish_ok(
                &job_id,
                if skipped {
                    "已跳过：相同标签和内容的镜像已存在"
                } else {
                    "镜像传输并导入完成"
                },
            ),
            Err(err) => {
                let _ = tokio::fs::remove_file(&temp).await;
                run_state.jobs.finish_err(&job_id, &err.to_string());
            }
        }
    });
    Ok(Json(ImportStarted { job_id: job.id }))
}

async fn worker_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<crate::progress::JobProgress>, AppError> {
    state
        .jobs
        .get(&id)
        .map(Json)
        .ok_or_else(|| AppError::not_found("节点镜像任务不存在"))
}

#[derive(Debug, Deserialize)]
struct ArchiveManifest {
    #[serde(rename = "Config")]
    config: String,
    #[serde(rename = "RepoTags", default)]
    tags: Option<Vec<String>>,
}

// Stream archives without extracting paths or retaining layer contents in memory.
fn archive_images(path: &FsPath) -> anyhow::Result<Vec<(String, String)>> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let reader: Box<dyn Read> = if is_gzip_archive(path) {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut archive = tar::Archive::new(reader);
    let mut manifests = Vec::<ArchiveManifest>::new();
    let mut configs = std::collections::HashMap::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let name = entry
            .path()?
            .to_string_lossy()
            .trim_start_matches("./")
            .to_string();
        if !entry.header().entry_type().is_file() || entry.size() > 4 * 1024 * 1024 {
            continue;
        }
        if name == "manifest.json" {
            manifests = serde_json::from_reader(&mut entry)?;
        } else if name.ends_with(".json") || name.starts_with("blobs/sha256/") {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            configs.insert(name, format!("sha256:{:x}", Sha256::digest(&bytes)));
        }
    }
    let mut result = Vec::new();
    for manifest in manifests {
        let Some(id) = configs.get(manifest.config.trim_start_matches("./")) else {
            return Ok(Vec::new());
        };
        let tags = manifest.tags.unwrap_or_default();
        if tags.is_empty() {
            return Ok(Vec::new());
        }
        for tag in tags {
            result.push((tag, id.clone()));
        }
    }
    Ok(result)
}

fn archive_is_installed(images: &[(String, String)], installed: &serde_json::Value) -> bool {
    !images.is_empty()
        && images.iter().all(|(tag, id)| {
            installed
                .get("images")
                .and_then(|v| v.as_array())
                .is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row.get("id").and_then(|v| v.as_str()) == Some(id.as_str())
                            && row
                                .get("repoTags")
                                .and_then(|v| v.as_array())
                                .is_some_and(|tags| {
                                    tags.iter().any(|v| v.as_str() == Some(tag.as_str()))
                                })
                    })
                })
        })
}

async fn runtime_image_report() -> Result<serde_json::Value, AppError> {
    let output = tokio::process::Command::new("k3s")
        .args(["crictl", "images", "--output", "json"])
        .kill_on_drop(true)
        .output()
        .await?;
    if !output.status.success() {
        return Err(AppError::internal("无法查询 K3s 容器运行时镜像"));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|_| AppError::internal("K3s 镜像清单格式不正确"))
}

async fn import_file(state: &AppState, path: &FsPath) -> Result<bool, AppError> {
    let archive = path.to_path_buf();
    let images = tokio::task::spawn_blocking(move || archive_images(&archive)).await;
    let _guard = state.image_runtime_import_lock.lock().await;
    if let Ok(Ok(images)) = images {
        if !images.is_empty()
            && runtime_image_report()
                .await
                .is_ok_and(|installed| archive_is_installed(&images, &installed))
        {
            return Ok(true);
        }
    }
    if is_gzip_archive(path) {
        import_gzip_file(path).await?;
        return Ok(false);
    }
    import_tar(path, None).await?;
    Ok(false)
}

async fn import_tar(path: &FsPath, platform: Option<&str>) -> Result<(), AppError> {
    let mut command = tokio::process::Command::new("k3s");
    command.arg("ctr");
    if platform.is_some() {
        command.args(["-n", "k8s.io"]);
    }
    command.args(["images", "import"]);
    if let Some(platform) = platform {
        command.args(["--platform", platform]);
    }
    let output = command
        .kill_on_drop(true)
        .arg(path)
        .output()
        .await
        .map_err(|e| AppError::internal(format!("执行 k3s 失败: {e}")))?;
    if !output.status.success() {
        return Err(AppError::internal(format!(
            "导入镜像失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

fn is_gzip_archive(path: &FsPath) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    name.ends_with(".tar.gz") || name.ends_with(".tgz")
}

async fn import_gzip_file(path: &FsPath) -> Result<(), AppError> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&path).map_err(|e| format!("打开 gzip 镜像包失败: {e}"))?;
        let mut decoder = flate2::read::GzDecoder::new(file);
        let mut child = std::process::Command::new("k3s")
            .args(["ctr", "images", "import", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("执行 k3s 失败: {e}"))?;
        let copy_result = {
            let mut stdin = child.stdin.take().ok_or("无法打开 k3s 标准输入")?;
            io::copy(&mut decoder, &mut stdin)
        };
        let output = child
            .wait_with_output()
            .map_err(|e| format!("等待 k3s 导入完成失败: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "导入镜像失败: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        copy_result.map_err(|e| format!("解压 gzip 镜像包失败: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| AppError::internal(format!("镜像导入任务失败: {e}")))?
    .map_err(AppError::internal)
}

async fn download_archive(
    State(state): State<AppState>,
    Path(raw): Path<String>,
    Query(q): Query<DirectoryQuery>,
) -> Result<Response, AppError> {
    let name = archive_name(&raw)?;
    let dir = selected_dir(&state, q.directory.as_deref())?;
    let path = dir.join(name);
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| AppError::not_found("镜像包不存在"))?;
    archive_response(file).await
}

async fn archive_response(file: tokio::fs::File) -> Result<Response, AppError> {
    let len = file.metadata().await?.len();
    let mut response = Response::new(Body::from_stream(ReaderStream::new(file)));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&len.to_string()).map_err(|e| AppError::internal(e.to_string()))?,
    );
    Ok(response)
}

async fn download_to(
    url: &str,
    token: &str,
    path: &FsPath,
    progress: Option<(crate::progress::JobHub, String)>,
) -> Result<(), AppError> {
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(std::time::Duration::from_secs(10)));
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build(connector);
    let req = hyper::Request::builder()
        .uri(url)
        .header(TOKEN_HEADER, token)
        .body(Full::new(Bytes::new()))
        .map_err(|e| AppError::internal(e.to_string()))?;
    let mut response = client
        .request(req)
        .await
        .map_err(|e| AppError::internal(format!("下载镜像包失败: {e}")))?;
    if !response.status().is_success() {
        return Err(AppError::internal(format!(
            "下载镜像包失败: HTTP {}",
            response.status()
        )));
    }
    let total = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    if let Some((jobs, id)) = &progress {
        jobs.set(id, "download", "正在从主节点传输镜像包", 0, total);
    }
    let mut file = tokio::fs::File::create(path).await?;
    let mut received = 0u64;
    while let Some(frame) = response.frame().await {
        let frame = frame.map_err(|e| AppError::internal(e.to_string()))?;
        if let Some(data) = frame.data_ref() {
            file.write_all(data).await?;
            received += data.len() as u64;
            if let Some((jobs, id)) = &progress {
                jobs.set(id, "download", "正在从主节点传输镜像包", received, total);
            }
        }
    }
    file.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_skip_requires_every_tag_and_matching_content() {
        let images = vec![("hub.example/map:1.0".into(), "sha256:abc".into())];
        let installed =
            serde_json::json!({"images":[{"id":"sha256:abc","repoTags":["hub.example/map:1.0"]}]});
        assert!(archive_is_installed(&images, &installed));
        assert!(!archive_is_installed(
            &[("hub.example/map:1.0".into(), "sha256:changed".into())],
            &installed
        ));
        assert!(!archive_is_installed(
            &[("hub.example/map:2.0".into(), "sha256:abc".into())],
            &installed
        ));
        let mut multiple = images.clone();
        multiple.push(("hub.example/tile:1.0".into(), "sha256:def".into()));
        assert!(!archive_is_installed(&multiple, &installed));
        assert!(!archive_is_installed(&[], &installed));
        assert!(!archive_is_installed(&images, &serde_json::json!({})));
    }

    #[test]
    fn docker_archive_metadata_is_read_from_tar_and_gzip_without_extraction() {
        use sha2::{Digest, Sha256};
        use std::io::Write;
        let config = br#"{"architecture":"amd64","os":"linux"}"#;
        let digest = format!("sha256:{:x}", Sha256::digest(config));
        for config_path in ["config.json", "blobs/sha256/config"] {
            let mut archive = tar::Builder::new(Vec::new());
            let manifest = serde_json::to_vec(&serde_json::json!([{"Config":config_path,"RepoTags":["hub.example/map:1.0"],"Layers":[]}])).unwrap();
            // Modern docker save can put manifest after the configuration blob.
            for (name, bytes) in [
                (config_path, config.as_slice()),
                ("manifest.json", manifest.as_slice()),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(bytes.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                archive.append_data(&mut header, name, bytes).unwrap();
            }
            let bytes = archive.into_inner().unwrap();
            for gzip in [false, true] {
                let path = std::env::temp_dir().join(format!(
                    "image-precheck-{}{}",
                    Uuid::new_v4(),
                    if gzip { ".tar.gz" } else { ".tar" }
                ));
                if gzip {
                    let mut encoder =
                        flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                    encoder.write_all(&bytes).unwrap();
                    std::fs::write(&path, encoder.finish().unwrap()).unwrap();
                } else {
                    std::fs::write(&path, &bytes).unwrap();
                }
                assert_eq!(
                    archive_images(&path).unwrap(),
                    vec![("hub.example/map:1.0".into(), digest.clone())]
                );
                std::fs::remove_file(path).unwrap();
            }
        }
    }

    #[test]
    fn offline_image_directories_follow_target_architecture() {
        let repo = FsPath::new("/srv/app/cangling-repo");
        assert_eq!(app_image_directory(repo, "x86_64").unwrap(), repo.join("apps/base-images/linux/amd64"));
        assert_eq!(app_image_directory(repo, "aarch64").unwrap(), repo.join("apps/base-images/linux/arm64"));
        assert!(app_image_directory(repo, "../../amd64").is_err());
        assert_eq!(default_image_directory(FsPath::new("/srv/app"), FsPath::new("/opt/cangling/images")).unwrap(), app_image_directory(repo, std::env::consts::ARCH).unwrap());
        assert_eq!(default_image_directory(FsPath::new("/srv/app"), FsPath::new("/custom/images")).unwrap(), PathBuf::from("/custom/images"));
    }

    #[tokio::test]
    async fn stable_images_replace_versioned_candidates_without_crossing_architectures() {
        let root = std::env::temp_dir().join(format!("app-images-{}", Uuid::new_v4()));
        let amd64 = app_image_directory(&root, "amd64").unwrap();
        let arm64 = app_image_directory(&root, "arm64").unwrap();
        std::fs::create_dir_all(&amd64).unwrap();
        std::fs::create_dir_all(&arm64).unwrap();
        for name in ["cangling-map-linux-amd64.tar.gz", "cangling-map-0.1.25-linux-amd64.tar.gz", "cangling-broker-v0.1.73-linux-amd64.tar.gz", "gdal-base-v4.2.35-linux-amd64.tar.gz", "cangling-map-linux-amd64.tar.gz.sha256"] {
            std::fs::write(amd64.join(name), b"archive").unwrap();
        }
        std::fs::write(arm64.join("cangling-map-linux-arm64.tar.gz"), b"arm").unwrap();
        assert_eq!(package_names(&amd64).await.unwrap(), vec!["cangling-broker-v0.1.73-linux-amd64.tar.gz", "cangling-map-linux-amd64.tar.gz", "gdal-base-v4.2.35-linux-amd64.tar.gz"]);
        assert_eq!(package_names(&arm64).await.unwrap(), vec!["cangling-map-linux-arm64.tar.gz"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn validates_archive_names() {
        assert!(archive_name("images.tar.gz").is_ok());
        assert!(archive_name("../images.tar").is_err());
        assert!(archive_name("image.zip").is_err());
    }
    #[test]
    fn escapes_query_values() {
        assert_eq!(query_escape("/opt/a b"), "%2Fopt%2Fa%20b");
    }
    #[test]
    fn hides_k3s_system_and_digest_only_images() {
        assert!(!visible_image("docker.io/rancher/mirrored-pause:3.6"));
        assert!(!visible_image("sha256:2d61ae04c2b8"));
        assert!(!visible_image("docker.io.rancher/legacy:test"));
        assert!(visible_image("registry.example.com/np4/service:latest"));
    }
    #[test]
    fn detects_gzip_image_archives() {
        assert!(is_gzip_archive(FsPath::new("image.tar.gz")));
        assert!(is_gzip_archive(FsPath::new("IMAGE.TGZ")));
        assert!(!is_gzip_archive(FsPath::new("image.tar")));
    }
    #[test]
    fn validates_node_image_references() {
        assert!(validate_image_refs(&["registry/app:latest".into()]).is_ok());
        assert!(validate_image_refs(&["--all".into()]).is_err());
        assert!(validate_image_refs(&["bad image".into()]).is_err());
    }
    #[test]
    fn parses_ctr_image_names_and_sizes() {
        let output = "REF TYPE DIGEST SIZE PLATFORMS LABELS\nregistry.local/team/broker:1.2 application/vnd.oci.image.manifest.v1+json sha256:abc 35.6 MiB linux/amd64 -\ndocker.io/rancher/pause:3.6 application/vnd.oci.image.manifest.v1+json sha256:def 300.0 KiB linux/amd64 -\n";
        let images = parse_image_list(output);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].name, "registry.local/team/broker:1.2");
        assert_eq!(images[0].size, 37_329_306);
    }
}
