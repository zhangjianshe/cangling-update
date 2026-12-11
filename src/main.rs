mod accelerator_integration;
mod accelerators;
mod api;
mod auth;
mod backup;
mod binaries;
mod cangling_apps;
mod cangling_data_init;
mod cert;
mod certificate_manager;
mod cluster;
mod db;
mod dbadmin;
mod k3s_db;
mod dbbackup;
mod docker;
mod error;
mod hostinfo;
mod hosts;
mod worker_deploy;
mod images;
mod jar_store;
mod jar_upgrade;
mod k3s;
mod k3s_resources;
mod models;
mod nginx_stats;
mod password_policy;
mod paths;
mod port_forward;
mod progress;
mod repo;
mod drive_sync;
mod self_upgrade;
mod service;
mod state;
mod storage;
mod term;
mod tunnel;
mod tunnel_keys;
mod update;

use anyhow::{bail, Context};
use clap::{Parser, Subcommand};
use docker::Docker;
use paths::AppPaths;
use state::AppState;
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};

const DEFAULT_ADMIN_USERNAME: &str = "admin";
const DEFAULT_ADMIN_PASSWORD: &str = "-Cangling@zky";

#[derive(Parser, Debug)]
#[command(
    name = "cangling-update",
    version,
    about = "Single-binary docker-compose update console"
)]
struct Cli {
    /// Listen address
    #[arg(long, env = "CANGLING_BIND", default_value = "0.0.0.0")]
    bind: String,

    /// Listen port
    #[arg(long, env = "CANGLING_PORT", default_value_t = 5400)]
    port: u16,

    /// 容器镜像离线包目录
    #[arg(
        long,
        env = "CANGLING_IMAGES_DIR",
        default_value = "/opt/cangling/images"
    )]
    images_dir: PathBuf,

    /// Config directory (default: <executable-dir>/config)
    #[arg(long, env = "CANGLING_HOME", global = true)]
    data_dir: Option<PathBuf>,

    /// 集群角色：standalone（默认）/ master / worker
    #[arg(long, env = "CANGLING_ROLE", default_value = "standalone")]
    role: String,

    /// master 地址（worker 角色用），例如 http://10.1.1.5:5400；不填则 UDP 广播自动发现
    #[arg(long, env = "CANGLING_MASTER")]
    master: Option<String>,

    /// 集群共享令牌（master / worker 角色必须一致）
    #[arg(long, env = "CANGLING_CLUSTER_TOKEN", global = true)]
    cluster_token: Option<String>,

    /// UDP 发现端口（默认 5401）
    #[arg(long, env = "CANGLING_DISCOVERY_PORT", default_value_t = cluster::DEFAULT_DISCOVERY_PORT)]
    discovery_port: u16,

    /// 启用经过登录认证的 WebSocket SSH 隧道（默认启用，固定目标 127.0.0.1:22）
    #[arg(long, env = "CANGLING_TUNNEL_ENABLED", default_value_t = true)]
    tunnel_enabled: bool,

    /// WebSocket SSH 隧道最大并发连接数
    #[arg(long, env = "CANGLING_TUNNEL_MAX_CONNECTIONS", default_value_t = 4)]
    tunnel_max_connections: usize,

    /// WebSocket SSH 隧道双向无流量空闲超时（秒）
    #[arg(long, env = "CANGLING_TUNNEL_IDLE_SECS", default_value_t = 900)]
    tunnel_idle_secs: u64,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// 签发控制台登录会话（供维护中心自动登录，不打印密码）
    IssueSession {
        /// 用户名；只有一个账号时可省略
        #[arg(short, long)]
        username: Option<String>,
    },
    /// 在主机上重置登录密码（忘记密码时使用）
    ResetPassword {
        /// 用户名；只有一个账号时可省略
        #[arg(short, long)]
        username: Option<String>,
        /// 新密码；省略则自动生成并打印一次
        #[arg(short, long)]
        password: Option<String>,
    },
    /// 修改登录密码（可同步到所有在线工作节点）
    ChangePassword {
        /// 用户名；只有一个账号时可省略
        #[arg(short, long)]
        username: Option<String>,
        /// 新密码；省略则自动生成并打印一次
        #[arg(short, long)]
        password: Option<String>,
        /// 同步到所有在线工作节点（需要集群令牌）
        #[arg(long)]
        sync: bool,
    },
    /// 将当前程序安装为 systemd 服务（工作目录为程序所在目录）
    InstallService,
    /// 从 systemd 卸载本服务
    UninstallService,
    /// 显示当前程序版本
    Version,
    /// 重启本服务
    Restart,
    /// 检查 GitHub Release 并下载新版本（同时保存 x86_64 与 ARM64，供 master 给 worker 升级；不重启服务）
    Update {
        /// 只检查是否有新版本，不下载
        #[arg(long)]
        check: bool,
        /// 即使版本相同或更旧也强制下载替换
        #[arg(long)]
        force: bool,
        /// HTTP/HTTPS/SOCKS 代理，例如 http://10.1.1.2:7890（也可设 https_proxy）
        #[arg(long, env = "HTTPS_PROXY")]
        proxy: Option<String>,
        /// 把一份二进制导入 updates/（按 ELF 识别架构），离线时给 master 补齐另一架构
        #[arg(long, value_name = "FILE")]
        import: Option<PathBuf>,
    },
    /// 只读采集加速器诊断，输出 JSON；--cluster 同时检查 K3s 资源
    Devices {
        #[arg(long)]
        cluster: bool,
    },
    /// 采集主机信息，写入程序目录下的 info.md
    Hostinfo {
        /// 输出路径（默认：程序所在目录/info.md）
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// 保存主机备注，并在 hostinfo 输出的最后显示；传空字符串可清除
        #[arg(long)]
        note: Option<String>,
    },
    /// 检测 k3s：写入 Traefik 入口端口配置（HTTP 8020 / HTTPS 8443），并确保 /root/.kube/config
    #[command(name = "fix-k3s")]
    FixK3s,
    /// TCP 端口转发（默认将 0.0.0.0:7600 转发到 127.0.0.1:22）
    PortForward {
        /// 本地监听地址
        #[arg(long, default_value = "0.0.0.0")]
        listen_host: String,
        /// 本地监听端口
        #[arg(long, default_value_t = 7600)]
        listen_port: u16,
        /// 转发目标地址
        #[arg(long, default_value = "127.0.0.1")]
        target_host: String,
        /// 转发目标端口
        #[arg(long, default_value_t = 22)]
        target_port: u16,
    },
    /// 通过认证 WebSocket 建立本地 TCP 入口（服务端固定连接 127.0.0.1:22）
    TunnelClient {
        /// WebSocket 地址，例如 wss://host/update/api/tunnel/ws
        #[arg(long)]
        url: String,
        /// 本地监听地址
        #[arg(long, default_value = "127.0.0.1:10022")]
        listen: String,
        /// 控制台登录会话令牌文件（权限必须为 0600）；与 --identity 二选一
        #[arg(long, conflicts_with = "identity")]
        token_file: Option<PathBuf>,
        /// OpenSSH Ed25519 私钥（权限必须为 0600）；与 --token-file 二选一
        #[arg(long, conflicts_with = "token_file")]
        identity: Option<PathBuf>,
    },
    /// 将 OpenSSH Ed25519 公钥加入隧道授权列表
    AuthorizeTunnelKey {
        /// 公钥文件（ssh-keygen 生成的 .pub 文件）
        #[arg(long)]
        public_key: PathBuf,
    },
    /// 安装内置维护公钥到隧道授权列表和主机 root SSH 授权列表
    InitCert,
    /// 计算文件的 SHA-256 哈希并在同目录生成 <文件名>.sha256 校验文件
    FileHash {
        /// 待计算哈希的文件路径
        file: PathBuf,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // The HTTP handler reads these process-wide settings. Mirror parsed CLI values so
    // command-line flags and environment variables have exactly the same behavior.
    std::env::set_var(
        "CANGLING_TUNNEL_ENABLED",
        if cli.tunnel_enabled { "true" } else { "false" },
    );
    std::env::set_var(
        "CANGLING_TUNNEL_MAX_CONNECTIONS",
        cli.tunnel_max_connections.to_string(),
    );
    std::env::set_var(
        "CANGLING_TUNNEL_IDLE_SECS",
        cli.tunnel_idle_secs.to_string(),
    );

    match cli.command {
        Some(Command::IssueSession { username }) => {
            let paths = AppPaths::resolve(cli.data_dir)?;
            return issue_session_cli(&paths, username);
        }
        Some(Command::ResetPassword { username, password }) => {
            let paths = AppPaths::resolve(cli.data_dir)?;
            return reset_password(&paths, username, password);
        }
        Some(Command::ChangePassword {
            username,
            password,
            sync,
        }) => {
            let paths = AppPaths::resolve(cli.data_dir)?;
            return change_password(
                &paths,
                cli.cluster_token.as_deref(),
                username,
                password,
                sync,
            )
            .await;
        }
        Some(Command::InstallService) => {
            let role = cluster::Role::parse(&cli.role).map_err(|e| anyhow::anyhow!("{e}"))?;
            if matches!(role, cluster::Role::Master | cluster::Role::Worker)
                && cli
                    .cluster_token
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
            {
                anyhow::bail!("master / worker 角色必须设置 --cluster-token");
            }
            return service::install(service::InstallOptions {
                bind: &cli.bind,
                port: cli.port,
                images_dir: &cli.images_dir,
                data_dir: cli.data_dir.as_deref(),
                role: &cli.role,
                master: cli.master.as_deref(),
                cluster_token: cli.cluster_token.as_deref(),
                discovery_port: cli.discovery_port,
                tunnel_enabled: cli.tunnel_enabled,
                tunnel_max_connections: cli.tunnel_max_connections,
                tunnel_idle_secs: cli.tunnel_idle_secs,
            });
        }
        Some(Command::UninstallService) => {
            return service::uninstall();
        }
        Some(Command::Version) => {
            println!("v{}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(Command::Restart) => {
            return service::restart();
        }
        Some(Command::Update {
            check,
            force,
            proxy,
            import,
        }) => {
            if let Some(path) = import {
                return update::import(&path);
            }
            return update::run(check, force, proxy);
        }
        Some(Command::Devices { cluster }) => {
            let host = tokio::task::spawn_blocking(accelerators::local_report).await?;
            let report = if cluster {
                accelerators::cluster_inventory(vec![host]).await?
            } else {
                host
            };
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(());
        }
        Some(Command::Hostinfo { output, note }) => {
            let paths = AppPaths::resolve(cli.data_dir)?;
            return hostinfo::run(&paths, output, note);
        }
        Some(Command::FixK3s) => {
            return k3s::fix();
        }
        Some(Command::PortForward {
            listen_host,
            listen_port,
            target_host,
            target_port,
        }) => {
            return port_forward::run(&listen_host, listen_port, &target_host, target_port).await;
        }
        Some(Command::TunnelClient {
            url,
            listen,
            token_file,
            identity,
        }) => {
            return tunnel::client(&url, &listen, token_file.as_deref(), identity.as_deref()).await;
        }
        Some(Command::AuthorizeTunnelKey { public_key }) => {
            let paths = AppPaths::resolve(cli.data_dir)?;
            return tunnel::authorize_key(&paths.config_dir, &public_key);
        }
        Some(Command::InitCert) => {
            let paths = AppPaths::resolve(cli.data_dir)?;
            return cert::init(&paths.config_dir);
        }
        Some(Command::FileHash { file }) => {
            return file_hash_cli(&file);
        }
        None => {
            if service::is_installed() && !service::running_as_systemd_service() {
                return service::print_installed_access();
            }
        }
    }

    let paths = AppPaths::resolve(cli.data_dir)?;
    init_logging(&paths.log_file);

    match service::repair_noninteractive_shell(cli.port) {
        Ok(true) => tracing::info!("已修复 root .bashrc 中的主机信息命令，非交互 SSH 不再产生输出"),
        Ok(false) => {}
        Err(error) => tracing::warn!(error = %error, "自动修复 SSH 非交互 shell 输出失败"),
    }

    let cluster_cfg = cluster::ClusterConfig {
        role: cluster::Role::parse(&cli.role).map_err(|e| anyhow::anyhow!("{e}"))?,
        token: cli.cluster_token.clone(),
        master_url: cli.master.clone(),
        discovery_port: cli.discovery_port,
    };
    if matches!(
        cluster_cfg.role,
        cluster::Role::Master | cluster::Role::Worker
    ) && cluster_cfg
        .token
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        bail!("集群角色 master/worker 需要 --cluster-token（或 CANGLING_CLUSTER_TOKEN）");
    }

    let conn = db::open(&paths.db_path)?;
    nginx_stats::ensure_schema(&conn)?;
    let configured_admin_password = std::env::var("CANGLING_ADMIN_PASSWORD")
        .ok()
        .filter(|password| !password.trim().is_empty());
    ensure_initial_admin(&conn, configured_admin_password.as_deref())?;
    let docker = Docker::detect().await;
    let docker_meta = docker.meta().await;

    tracing::info!(
        exe_dir = %paths.exe_dir.display(),
        config = %paths.config_dir.display(),
        db = %paths.db_path.display(),
        logs = %paths.logs_dir.display(),
        log = %paths.log_file.display(),
        docker = ?docker_meta.version,
        compose = %docker_meta.compose,
        docker_available = docker_meta.available,
        "starting cangling-update"
    );

    let addr: SocketAddr = format!("{}:{}", cli.bind, cli.port)
        .parse()
        .with_context(|| format!("invalid listen address {}:{}", cli.bind, cli.port))?;

    let state = AppState::new(
        paths,
        conn,
        docker,
        cli.port,
        cluster_cfg.clone(),
        cli.images_dir,
    );
    if let Err(error) = images::recover_image_api_jobs(&state) {
        tracing::warn!(%error, "启动时无法恢复镜像 API 任务");
    }
    let app = api::router(state.clone());

    tokio::spawn(dbbackup::scheduler(state.clone()));
    tokio::spawn(nginx_stats::scheduler(state.clone()));

    if cluster_cfg.role != cluster::Role::Worker {
        tokio::spawn(images::monitor(state.clone()));
    }

    // 集群后台任务
    if cluster_cfg.role == cluster::Role::Master {
        match crate::binaries::seed_own_binary(&state.paths.exe_dir) {
            Ok(arch) => {
                let missing: Vec<_> = crate::binaries::inventory(&state.paths.exe_dir)
                    .into_iter()
                    .filter(|b| !b.available)
                    .map(|b| b.label)
                    .collect();
                if missing.is_empty() {
                    tracing::info!(
                        "升级二进制已就绪（本机 {}）：{}",
                        arch.label(),
                        crate::binaries::updates_dir(&state.paths.exe_dir).display()
                    );
                } else {
                    tracing::warn!(
                        "已写入本机 {} 升级二进制；缺少 {}。不同架构的 worker 无法自动升级。请把对应文件放到 {}，或执行 cangling-update update / update --import",
                        arch.label(),
                        missing.join("、"),
                        crate::binaries::updates_dir(&state.paths.exe_dir).display()
                    );
                }
            }
            Err(err) => tracing::warn!("无法写入本机升级二进制：{err:#}"),
        }
        tokio::spawn(cluster::server::maintain_self_node(state.clone()));
        if let Some(cid) = cluster_cfg.cluster_id() {
            let announce = hostinfo::primary_ip();
            let port = cluster_cfg.discovery_port;
            let http_port = cli.port;
            let cid = cid.clone();
            tokio::spawn(async move {
                if let Err(err) = cluster::discovery::serve(port, &cid, &announce, http_port).await
                {
                    tracing::error!("集群发现服务退出：{err:#}");
                }
            });
        }
    } else if cluster_cfg.role == cluster::Role::Worker {
        tokio::spawn(cluster::client::run(state.clone()));
    }

    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("web interface http://{addr}");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    Ok(())
}

async fn change_password(
    paths: &AppPaths,
    token: Option<&str>,
    username: Option<String>,
    password: Option<String>,
    sync: bool,
) -> anyhow::Result<()> {
    let conn = db::open(&paths.db_path)?;
    let names = db::list_usernames(&conn)?;
    if names.is_empty() {
        bail!("还没有管理员账号。请先打开网页完成初始化。");
    }

    let username = match username {
        Some(u) => u,
        None if names.len() == 1 => names[0].clone(),
        None => bail!(
            "存在多个用户，请指定 --username。当前用户：{}",
            names.join(", ")
        ),
    };

    let Some(user) = db::get_user_by_name(&conn, &username)? else {
        bail!("用户不存在：{username}。当前用户：{}", names.join(", "));
    };

    let (password, generated) = match password {
        Some(p) => (p, false),
        None => (generate_password()?, true),
    };
    auth::validate_password(&password).map_err(|e| anyhow::anyhow!("{e}"))?;
    let hash = auth::hash_password(&password).map_err(|e| anyhow::anyhow!("{e}"))?;
    db::update_password_hash(&conn, &user.id, &hash)?;
    db::delete_sessions_for_user(&conn, &user.id)?;

    eprintln!("已修改用户 {username} 的密码，旧登录会话已全部失效。");
    if generated {
        println!("{password}");
        eprintln!("请立即登录。以上密码只显示一次。");
    }

    if sync {
        let token = token.map(str::trim).filter(|s| !s.is_empty());
        let Some(token) = token else {
            bail!("--sync 需要集群令牌（--cluster-token 或 CANGLING_CLUSTER_TOKEN）");
        };
        let workers = cluster::server::online_workers_in(&conn)?;
        let mut synced = 0usize;
        let mut failures = Vec::new();
        for (name, addr) in workers {
            let url = format!("http://{addr}/api/cluster/auth/sync");
            let body = serde_json::json!({
                "username": username.clone(),
                "password_hash": hash.clone(),
            });
            match cluster::http::post_json(&url, token, &body).await {
                Ok((status, _)) if status.is_success() => {
                    eprintln!("已同步到 {name}");
                    synced += 1;
                }
                Ok((status, value)) => {
                    let msg = value
                        .get("error")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| value.to_string());
                    eprintln!("同步失败 {name}：HTTP {status}: {msg}");
                    failures.push(name);
                }
                Err(e) => {
                    eprintln!("同步失败 {name}：{e:#}");
                    failures.push(name);
                }
            }
        }
        eprintln!("同步完成：成功 {synced} 个，失败 {} 个。", failures.len());
    }
    Ok(())
}

fn issue_session_cli(paths: &AppPaths, username: Option<String>) -> anyhow::Result<()> {
    let conn = db::open(&paths.db_path)?;
    let names = db::list_usernames(&conn)?;
    if names.is_empty() {
        println!("CK_SESSION|ok=0|error=needs_setup");
        return Ok(());
    }
    let username = match username {
        Some(u) => u,
        None if names.len() == 1 => names[0].clone(),
        None => {
            println!("CK_SESSION|ok=0|error=multiple_users");
            bail!(
                "存在多个用户，请指定 --username。当前用户：{}",
                names.join(", ")
            );
        }
    };
    let Some(user) = db::get_user_by_name(&conn, &username)? else {
        println!("CK_SESSION|ok=0|error=no_user");
        bail!("用户不存在：{username}");
    };
    let token = uuid::Uuid::new_v4().to_string();
    db::create_session(&conn, &token, &user.id)?;
    println!("CK_SESSION|ok=1|username={}|token={}", user.username, token);
    Ok(())
}

fn reset_password(
    paths: &AppPaths,
    username: Option<String>,
    password: Option<String>,
) -> anyhow::Result<()> {
    let conn = db::open(&paths.db_path)?;
    let names = db::list_usernames(&conn)?;
    if names.is_empty() {
        bail!("还没有管理员账号。请先打开网页完成初始化。");
    }

    let username = match username {
        Some(u) => u,
        None if names.len() == 1 => names[0].clone(),
        None => bail!(
            "存在多个用户，请指定 --username。当前用户：{}",
            names.join(", ")
        ),
    };

    let Some(user) = db::get_user_by_name(&conn, &username)? else {
        bail!("用户不存在：{username}。当前用户：{}", names.join(", "));
    };

    let (password, generated) = match password {
        Some(p) => (p, false),
        None => (generate_password()?, true),
    };
    auth::validate_password(&password).map_err(|e| anyhow::anyhow!("{e}"))?;
    let hash = auth::hash_password(&password).map_err(|e| anyhow::anyhow!("{e}"))?;
    db::update_password_hash(&conn, &user.id, &hash)?;
    db::delete_sessions_for_user(&conn, &user.id)?;

    eprintln!("已重置用户 {username} 的密码，旧登录会话已全部失效。");
    if generated {
        println!("{password}");
        eprintln!("请立即登录并自行改密。以上密码只显示一次。");
    }
    Ok(())
}

fn init_logging(log_file: &Path) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let stderr_layer = fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal());

    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file)
    {
        Ok(file) => {
            let file_layer = fmt::layer()
                .with_writer(std::sync::Mutex::new(file))
                .with_ansi(false);
            tracing_subscriber::registry()
                .with(filter)
                .with(stderr_layer)
                .with(file_layer)
                .init();
        }
        Err(err) => {
            eprintln!(
                "无法写入日志文件 {}：{err}，仅输出到终端",
                log_file.display()
            );
            tracing_subscriber::registry()
                .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
                .with(stderr_layer)
                .init();
        }
    }
}

fn generate_password() -> anyhow::Result<String> {
    password_policy::PasswordPolicy::from_env()
        .and_then(|policy| policy.generate())
        .map_err(anyhow::Error::msg)
}

fn ensure_initial_admin(
    conn: &rusqlite::Connection,
    configured_password: Option<&str>,
) -> anyhow::Result<()> {
    if db::user_count(conn)? > 0 {
        return Ok(());
    }

    let password = configured_password.unwrap_or(DEFAULT_ADMIN_PASSWORD);
    auth::validate_password(password)
        .map_err(|error| anyhow::anyhow!("初始管理员密码不符合规则：{error}"))?;
    let hash = auth::hash_password(password).map_err(|error| anyhow::anyhow!("{error}"))?;
    db::insert_user(
        conn,
        &uuid::Uuid::new_v4().to_string(),
        DEFAULT_ADMIN_USERNAME,
        &hash,
    )?;
    if configured_password.is_some() {
        tracing::warn!("尚未配置管理员，已使用 CANGLING_ADMIN_PASSWORD 创建 admin 账号");
    } else {
        tracing::warn!("尚未配置管理员，已使用缺省初始密码创建 admin 账号；请登录后立即修改密码");
    }
    Ok(())
}

fn write_file_hash(path: &Path) -> anyhow::Result<(PathBuf, String)> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let meta = std::fs::metadata(path)
        .with_context(|| format!("无法读取文件：{}", path.display()))?;
    if !meta.is_file() {
        bail!("目标不是普通文件：{}", path.display());
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .context("输入路径缺少有效 UTF-8 文件名")?;

    let mut reader = std::fs::File::open(path)
        .with_context(|| format!("无法打开文件：{}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("读取文件失败：{}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = format!("{:x}", hasher.finalize());
    let line = format!("{digest} {file_name}\n");

    let out_name = format!("{file_name}.sha256");
    let out_path = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(&out_name),
        _ => PathBuf::from(&out_name),
    };
    std::fs::write(&out_path, &line)
        .with_context(|| format!("写入校验文件失败：{}", out_path.display()))?;
    Ok((out_path, line))
}

fn file_hash_cli(path: &Path) -> anyhow::Result<()> {
    let (out_path, line) = write_file_hash(path)?;
    println!("已生成 {}：{}", out_path.display(), line.trim_end());
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutting down");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_database() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE users (
                id TEXT PRIMARY KEY,
                username TEXT NOT NULL UNIQUE,
                password_hash TEXT NOT NULL,
                created_at TEXT NOT NULL
            );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn initial_admin_uses_default_and_is_not_overwritten() {
        let conn = user_database();
        ensure_initial_admin(&conn, None).unwrap();
        let original = db::get_user_by_name(&conn, DEFAULT_ADMIN_USERNAME)
            .unwrap()
            .unwrap();

        ensure_initial_admin(&conn, Some("Another-valid!Password")).unwrap();
        let unchanged = db::get_user_by_name(&conn, DEFAULT_ADMIN_USERNAME)
            .unwrap()
            .unwrap();

        assert_eq!(db::user_count(&conn).unwrap(), 1);
        assert_eq!(original.password_hash, unchanged.password_hash);
    }

    #[test]
    fn file_hash_writes_sidecar_sha256_and_parses_cli() {
        let parsed = Cli::try_parse_from(["cangling-update", "file-hash", "/tmp/demo.zip"]).unwrap();
        match parsed.command {
            Some(Command::FileHash { file }) => assert_eq!(file, PathBuf::from("/tmp/demo.zip")),
            other => panic!("unexpected command: {other:?}"),
        }

        let dir = std::env::temp_dir().join(format!("cangling-file-hash-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("sys_region_full.zip");
        std::fs::write(&target, b"hello world\n").unwrap();

        let (out_path, line) = write_file_hash(&target).unwrap();
        assert_eq!(out_path, dir.join("sys_region_full.zip.sha256"));
        let expected = "a948904f2f0f479b8f8197694b30184b0d2ed1c1cd2a1ec0fb85d299a192a447 sys_region_full.zip\n";
        assert_eq!(line, expected);
        assert_eq!(std::fs::read_to_string(&out_path).unwrap(), expected);

        assert!(write_file_hash(&dir).is_err());
        assert!(write_file_hash(&dir.join("missing.zip")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
