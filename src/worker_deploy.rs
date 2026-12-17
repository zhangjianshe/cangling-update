//! Deploy only the cangling-update agent over managed SSH connections.
use crate::{
    binaries::{self, Arch},
    cluster::Role,
    error::AppError,
    hosts::WorkerSshHost,
    state::AppState,
};
use axum::{extract::State, routing::get, Json, Router};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command};

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/hosts/deploy-workers", get(options).post(start))
}
fn require_master(s: &AppState) -> Result<(), AppError> {
    if s.cluster.role != Role::Master || s.cluster.token.as_deref().unwrap_or("").is_empty() {
        return Err(AppError::bad("请在 master 主节点上部署工作节点"));
    }
    Ok(())
}
async fn options(State(s): State<AppState>) -> Result<Json<serde_json::Value>, AppError> {
    require_master(&s)?;
    let ip = crate::hostinfo::primary_ip();
    let host = if ip.contains(':') {
        format!("[{ip}]")
    } else {
        ip
    };
    Ok(Json(
        json!({"master_url":format!("http://{host}:{}",s.port),"worker_port":5400,"version":env!("CARGO_PKG_VERSION")}),
    ))
}
#[derive(Deserialize)]
struct Request {
    host_ids: Vec<String>,
    master_url: String,
}
fn master_url(raw: &str) -> Result<String, AppError> {
    let url = raw.trim().trim_end_matches('/');
    let uri = url
        .parse::<axum::http::Uri>()
        .map_err(|_| AppError::bad("主节点地址无效"))?;
    let invalid_host = uri.host().is_some_and(|h| {
        h.eq_ignore_ascii_case("localhost")
            || h.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
    });
    if invalid_host
        || uri.scheme_str() != Some("http")
        || uri.host().is_none()
        || uri.authority().is_some_and(|v| v.as_str().contains('@'))
        || uri.query().is_some()
        || url.contains('#')
        || uri
            .host()
            .is_some_and(|v| matches!(v, "localhost" | "127.0.0.1" | "[::1]" | "0.0.0.0"))
    {
        return Err(AppError::bad(
            "请填写工作节点可访问的主节点 HTTP 地址，例如 http://192.168.3.122:5400",
        ));
    }
    Ok(url.into())
}
async fn start(
    State(s): State<AppState>,
    Json(body): Json<Request>,
) -> Result<Json<crate::progress::JobProgress>, AppError> {
    require_master(&s)?;
    if body.host_ids.is_empty() || body.host_ids.len() > 64 {
        return Err(AppError::bad("请选择 1 至 64 台工作节点"));
    }
    if s.init
        .lock()
        .map_err(|_| AppError::internal("init lock"))?
        .running
    {
        return Err(AppError::conflict(
            "集群初始化正在执行，请完成后再部署工作节点",
        ));
    }
    let master = master_url(&body.master_url)?;
    let hosts = crate::hosts::worker_deploy_hosts(&s, &body.host_ids)?;
    let guard = s
        .lock_project("worker-deploy")
        .try_lock_owned()
        .map_err(|_| AppError::conflict("已有工作节点部署任务执行中"))?;
    let job = s.jobs.create();
    let id = job.id.clone();
    tokio::spawn(async move {
        let _guard = guard;
        let total = hosts.len() as u64;
        let mut results = Vec::new();
        let mut failed = 0;
        for (index, host) in hosts.into_iter().enumerate() {
            let previous = results.join("\n");
            let mut progress = |stage: &str| {
                s.jobs.set(
                    &id,
                    "worker-deploy",
                    &format!("{previous}\n{}（{}）：{stage}", host.name, host.host).trim(),
                    index as u64,
                    total,
                )
            };
            match deploy(&s, &host, &master, &id, &mut progress).await {
                Ok(summary) => results.push(format!("✓ {}（{}）：{summary}", host.name, host.host)),
                Err(error) => {
                    failed += 1;
                    results.push(format!(
                        "✗ {}（{}）：{}",
                        host.name,
                        host.host,
                        sanitize(&error.to_string(), &s, &host)
                    ));
                }
            }
            s.jobs.set(
                &id,
                "worker-deploy",
                &results.join("\n"),
                index as u64 + 1,
                total,
            );
        }
        let message = format!(
            "部署完成：成功 {}，失败 {failed}\n{}",
            total - failed,
            results.join("\n")
        );
        if failed == 0 {
            s.jobs.finish_ok(&id, &message);
        } else {
            s.jobs.finish_err(&id, &message);
        }
    });
    Ok(Json(job))
}
fn sanitize(text: &str, s: &AppState, host: &WorkerSshHost) -> String {
    let mut output = text.to_owned();
    for secret in [s.cluster.token.as_deref(), host.password.as_deref()]
        .into_iter()
        .flatten()
        .filter(|v| !v.is_empty())
    {
        output = output.replace(secret, "[已隐藏]");
    }
    output.chars().take(6000).collect()
}
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
struct Askpass(Option<PathBuf>);
impl Drop for Askpass {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}
fn ssh(s: &AppState, h: &WorkerSshHost, remote: &str) -> Result<(Command, Askpass), AppError> {
    let mut c = Command::new("ssh");
    c.args([
        "-p",
        &h.port.to_string(),
        "-o",
        "ConnectTimeout=12",
        "-o",
        "ServerAliveInterval=10",
        "-o",
        "ServerAliveCountMax=2",
        "-o",
        "StrictHostKeyChecking=accept-new",
        "-o",
        &format!(
            "UserKnownHostsFile={}",
            s.paths.config_dir.join("ssh-known-hosts").display()
        ),
        "-o",
        "NumberOfPasswordPrompts=1",
    ]);
    if h.password.is_none() {
        c.args(["-o", "BatchMode=yes"]);
    }
    let ask =
        crate::hosts::prepare_askpass(c.as_std_mut(), h.password.as_deref(), &s.paths.config_dir)?;
    c.arg(format!("{}@{}", h.username, h.host))
        .arg(remote)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    Ok((c, Askpass(ask)))
}
async fn run(
    s: &AppState,
    h: &WorkerSshHost,
    script: &str,
    limit: u64,
) -> Result<String, AppError> {
    let (mut c, _ask) = ssh(s, h, "sh -s")?;
    let mut child = c
        .spawn()
        .map_err(|e| AppError::bad(format!("SSH 无法启动：{e}")))?;
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| AppError::internal("SSH stdin"))?;
    let work = async {
        let write = async move {
            input.write_all(script.as_bytes()).await?;
            input.shutdown().await?;
            drop(input);
            Ok::<(), std::io::Error>(())
        };
        let (write, output) = tokio::join!(write, child.wait_with_output());
        write?;
        output
    };
    let output = tokio::time::timeout(Duration::from_secs(limit), work)
        .await
        .map_err(|_| AppError::bad("SSH 操作超时，请检查节点连接及服务状态"))?
        .map_err(|e| AppError::bad(format!("SSH 执行失败：{e}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if !output.status.success() {
        return Err(AppError::bad(format!(
            "SSH 操作失败（退出码 {:?}）：{} {}",
            output.status.code(),
            stdout.trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(stdout)
}
async fn upload(
    s: &AppState,
    h: &WorkerSshHost,
    file: &Path,
    remote: &str,
) -> Result<(), AppError> {
    let script = format!(
        "umask 077; mkdir -- {dir} && cat > {file}",
        dir = quote(remote),
        file = quote(&format!("{remote}/candidate"))
    );
    let (mut c, _ask) = ssh(s, h, &script)?;
    let mut child = c.spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| AppError::internal("SSH stdin"))?;
    let mut file = tokio::fs::File::open(file).await?;
    let task = async {
        let send = async move {
            tokio::io::copy(&mut file, &mut stdin).await?;
            stdin.shutdown().await?;
            drop(stdin);
            Ok::<(), std::io::Error>(())
        };
        let (sent, output) = tokio::join!(send, child.wait_with_output());
        let output = output?;
        if output.status.success() {
            sent?;
        }
        Ok::<_, std::io::Error>(output)
    };
    let output = tokio::time::timeout(Duration::from_secs(300), task)
        .await
        .map_err(|_| AppError::bad("传输程序超时，请检查 SSH 网络"))??;
    if !output.status.success() {
        return Err(AppError::bad(format!(
            "传输失败：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}
fn binary(s: &AppState, arch: Arch) -> Result<PathBuf, AppError> {
    let repo = crate::repo::repo_root(&s.paths);
    let version = std::fs::read_to_string(repo.join("binaries/VERSION")).unwrap_or_default();
    if binaries::strip_v(&version) == env!("CARGO_PKG_VERSION") {
        let p = repo
            .join("binaries/linux")
            .join(match arch {
                Arch::Amd64 => "amd64",
                Arch::Arm64 => "arm64",
            })
            .join("cangling-update");
        if binaries::elf_arch_file(&p) == Some(arch) {
            return Ok(p);
        }
    }
    if Arch::host() == Some(arch) {
        return binaries::current_exe().map_err(AppError::from);
    }
    binaries::stored(&s.paths.exe_dir, arch)
        .and_then(|b| b.path)
        .map(PathBuf::from)
        .ok_or_else(|| {
            AppError::bad(format!(
                "缺少 {} 程序，请同步与主节点版本一致的 cangling-repo/binaries 或 updates/",
                arch.label()
            ))
        })
}
fn probe() -> &'static str {
    r#"set -eu
test "$(id -u)" = 0 || { echo '部署需要 root SSH 账号' >&2; exit 1; }
command -v systemctl >/dev/null || { echo '目标系统缺少 systemd' >&2; exit 1; }
test -s /etc/machine-id || { echo '目标节点缺少 machine-id' >&2; exit 1; }
printf 'CK_ARCH=%s\n' "$(uname -m)"
printf 'CK_MACHINE=%s\n' "$(cat /etc/machine-id)"
"#
}
fn value<'a>(output: &'a str, key: &str) -> Option<&'a str> {
    output
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .map(str::trim)
}
async fn deploy(
    s: &AppState,
    h: &WorkerSshHost,
    master: &str,
    id: &str,
    progress: &mut impl FnMut(&str),
) -> Result<String, AppError> {
    progress("检查 SSH、root 权限与 CPU 架构");
    let out = run(s, h, probe(), 30).await?;
    let machine =
        value(&out, "CK_MACHINE=").ok_or_else(|| AppError::bad("未能确认目标节点身份"))?;
    let own = std::fs::read_to_string("/etc/machine-id").unwrap_or_default();
    if machine.is_empty() || machine == own.trim() {
        return Err(AppError::bad("目标是本机或节点身份无效，已停止部署"));
    }
    let arch = Arch::parse(value(&out, "CK_ARCH=").unwrap_or(""))
        .ok_or_else(|| AppError::bad("目标 CPU 架构不受支持，仅支持 AMD64/ARM64"))?;
    let file = binary(s, arch)?;
    let checksum = format!("{:x}", Sha256::digest(tokio::fs::read(&file).await?));
    let remote = format!("/tmp/cangling-worker-{}", uuid::Uuid::new_v4());
    let result = async {
        progress(&format!("传输 {} 程序", arch.label()));
        upload(s, h, &file, &remote).await?;
        progress("检测现有服务状态，按实际路径更新或全新安装 worker 服务");
        let script = install_script(
            &remote,
            master,
            s.cluster.token.as_deref().unwrap_or(""),
            id,
            env!("CARGO_PKG_VERSION"),
            &checksum,
        );
        let output = run(s, h, &script, 180).await?;
        let node = value(&output, "CK_NODE_ID=")
            .ok_or_else(|| AppError::bad("安装后未获得工作节点 ID"))?;
        let action = value(&output, "CK_ACTION=").unwrap_or("installed");
        let target = value(&output, "CK_TARGET=").unwrap_or("/opt/cangling-update/cangling-update");
        uuid::Uuid::parse_str(node).map_err(|_| AppError::bad("工作节点 ID 无效"))?;
        progress("等待工作节点注册到当前主节点（最多 45 秒）");
        let started = chrono::Utc::now();
        let ver = env!("CARGO_PKG_VERSION");
        for _ in 0..45 {
            let online = {
                let db = s.db.lock().map_err(|_| AppError::internal("db lock"))?;
                db.query_row(
                    "SELECT role,version,last_seen FROM cluster_nodes WHERE id=?1",
                    [node],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .ok()
                .is_some_and(|(role, v, last)| {
                    role == "worker"
                        && binaries::strip_v(&v) == ver
                        && chrono::DateTime::parse_from_rfc3339(&last).is_ok_and(|t| {
                            t.with_timezone(&chrono::Utc) >= started
                                && (0..=20).contains(
                                    &chrono::Utc::now().signed_duration_since(t).num_seconds(),
                                )
                        })
                })
            };
            if online {
                let summary = if action == "updated" {
                    format!("已更新现有服务至 v{ver}（{target}）并重启，已注册到主节点")
                } else {
                    format!("已安装工作节点 v{ver}（{target}），已注册到主节点")
                };
                return Ok(summary);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err(AppError::bad(format!(
            "服务已安装，但 45 秒内未注册；请检查目标节点能否访问 {master}、集群令牌及服务日志"
        )))
    }
    .await;
    let _ = run(s, h, &format!("rm -rf -- {}", quote(&remote)), 15).await;
    result
}
fn install_script(
    remote: &str,
    master: &str,
    token: &str,
    id: &str,
    version: &str,
    checksum: &str,
) -> String {
    format!(
        "stage={}\nmaster={}\ntoken={}\njob={}\nexpected={}\nchecksum={}\n",
        quote(remote),
        quote(master),
        quote(token),
        quote(id),
        quote(&format!("v{version}")),
        quote(checksum)
    ) + r#"set -eu
umask 077
unset CANGLING_HOME CANGLING_ROLE CANGLING_PORT CANGLING_BIND CANGLING_MASTER CANGLING_CLUSTER_TOKEN CANGLING_IMAGES_DIR CANGLING_DISCOVERY_PORT CANGLING_TUNNEL_ENABLED CANGLING_TUNNEL_MAX_CONNECTIONS CANGLING_TUNNEL_IDLE_SECS
default_app=/opt/cangling-update
unit=/etc/systemd/system/cangling-update.service
bin_link=/usr/local/bin/cangling-update
trap 'rm -rf -- "$stage"' EXIT
test "$(sha256sum "$stage/candidate" | cut -d ' ' -f 1)" = "$checksum" || { echo '传输后 SHA-256 校验失败' >&2; exit 1; }
chmod 700 "$stage/candidate"
actual=$("$stage/candidate" version)
test "$actual" = "$expected" || { echo "程序版本不匹配：$actual；主节点 $expected，请先准备同版本程序" >&2; exit 1; }
exec_line=$(systemctl show -p ExecStart --value cangling-update 2>/dev/null || true)
env_line=$(systemctl show -p Environment --value cangling-update 2>/dev/null || true)
frag_path=$(systemctl show -p FragmentPath --value cangling-update 2>/dev/null || true)
if printf '%s %s' "$exec_line" "$env_line" | grep -Eq -- '--role[=[:space:]]+master|CANGLING_ROLE=master'; then echo '目标已有 master 服务，不能改为 worker' >&2; exit 1; fi
if [ -n "$exec_line" ]; then
 if printf '%s %s' "$exec_line" "$env_line" | grep -Eq -- '--role[=[:space:]]+worker|CANGLING_ROLE=worker'; then
  case "$exec_line $env_line" in *"$token"*) ;; *) echo '目标 worker 属于其他集群，未覆盖其配置' >&2; exit 1;; esac
 fi
fi
deploy_action=installed
app="$default_app"
target_exe="$default_app/cangling-update"
existing_exe=""
cfg_bind=0.0.0.0
cfg_port=5400
cfg_images_dir=""
cfg_data_dir=""
cfg_discovery_port=""
cfg_tunnel_disabled=0
cfg_tunnel_max=""
cfg_tunnel_idle=""
if [ -n "$exec_line" ]; then
 unit_exec_line=""
 if [ -n "$frag_path" ] && [ -f "$frag_path" ]; then
  unit_exec_line=$(grep -E '^[[:space:]]*ExecStart=' "$frag_path" | tail -n 1 || true)
 elif [ -f "$unit" ]; then
  unit_exec_line=$(grep -E '^[[:space:]]*ExecStart=' "$unit" | tail -n 1 || true)
 fi
 parsed=$(PARSE_EXEC="$exec_line" PARSE_ENV="$env_line" PARSE_UNIT_LINE="$unit_exec_line" awk '
  function unquote(s,  q) {
   if (length(s) >= 2) {
    q = substr(s, 1, 1)
    if ((q == "\"" || q == "\x27") && substr(s, length(s), 1) == q) {
     s = substr(s, 2, length(s) - 2)
     if (q == "\"") gsub(/\\"/, "\"", s)
    }
   }
   return s
  }
  function tokenize(str, arr,  n, i, len, c, q, tok, esc) {
   n = 0; i = 1; len = length(str); tok = ""; q = ""; esc = 0
   while (i <= len) {
    c = substr(str, i, 1)
    if (esc) { tok = tok c; esc = 0; i++; continue }
    if (q == "") {
     if (c ~ /[[:space:]]/) {
      if (tok != "") { arr[++n] = tok; tok = "" }
     } else if (c == "\"" || c == "\x27") {
      q = c
     } else if (c == "\\") {
      esc = 1
     } else {
      tok = tok c
     }
    } else if (q == "\"") {
     if (c == "\\") { esc = 1 }
     else if (c == "\"") { q = "" }
     else { tok = tok c }
    } else if (q == "\x27") {
     if (c == "\x27") { q = "" }
     else { tok = tok c }
    }
    i++
   }
   if (tok != "") arr[++n] = tok
   return n
  }
  BEGIN {
   env_str = ENVIRON["PARSE_ENV"]
   exec_str = ENVIRON["PARSE_EXEC"]
   unit_line = ENVIRON["PARSE_UNIT_LINE"]
   ne = tokenize(env_str, env_toks)
   for (i = 1; i <= ne; i++) {
    eq = index(env_toks[i], "=")
    if (eq > 1) {
     k = substr(env_toks[i], 1, eq - 1)
     v = unquote(substr(env_toks[i], eq + 1))
     if (k == "CANGLING_BIND") bind = v
     else if (k == "CANGLING_PORT") port = v
     else if (k == "CANGLING_IMAGES_DIR") images_dir = v
     else if (k == "CANGLING_HOME") data_dir = v
     else if (k == "CANGLING_DISCOVERY_PORT") discovery_port = v
     else if (k == "CANGLING_TUNNEL_ENABLED") tunnel_env = tolower(v)
     else if (k == "CANGLING_TUNNEL_MAX_CONNECTIONS") tunnel_max = v
     else if (k == "CANGLING_TUNNEL_IDLE_SECS") tunnel_idle = v
    }
   }
   exe = ""
   arg_source = ""
   if (unit_line != "") {
    arg_source = unit_line
    sub(/^[[:space:]]*ExecStart=[-@+:!|]*/, "", arg_source)
   } else if (index(exec_str, "path=") > 0 && index(exec_str, " ; ") > 0) {
    tmp = exec_str
    sub(/^.*path=/, "", tmp)
    sub(/ ; .*$/, "", tmp)
    exe = tmp
    if (index(exec_str, "argv[]=") > 0) {
     tmp2 = exec_str
     sub(/^.*argv\[\]=/, "", tmp2)
     sub(/ ; .*$/, "", tmp2)
     if (substr(tmp2, 1, length(exe)) == exe) {
      arg_source = substr(tmp2, length(exe) + 1)
     } else {
      arg_source = tmp2
     }
    }
   } else {
    arg_source = exec_str
   }
   na = tokenize(arg_source, toks)
   start_idx = 1
   if (exe == "" && na >= 1) {
    exe = toks[1]
    start_idx = 2
   }
   has_service_flags = 0
   has_tunnel_flag = 0
   for (i = start_idx; i <= na; i++) {
    t = toks[i]
    if (t == "--bind" && i < na) { bind = toks[++i] }
    else if (index(t, "--bind=") == 1) { bind = substr(t, 8) }
    else if (t == "--port" && i < na) { port = toks[++i] }
    else if (index(t, "--port=") == 1) { port = substr(t, 8) }
    else if (t == "--images-dir" && i < na) { images_dir = toks[++i] }
    else if (index(t, "--images-dir=") == 1) { images_dir = substr(t, 14) }
    else if (t == "--data-dir" && i < na) { data_dir = toks[++i] }
    else if (index(t, "--data-dir=") == 1) { data_dir = substr(t, 12) }
    else if (t == "--discovery-port" && i < na) { discovery_port = toks[++i]; has_service_flags = 1 }
    else if (index(t, "--discovery-port=") == 1) { discovery_port = substr(t, 18); has_service_flags = 1 }
    else if (t == "--tunnel-enabled") { has_tunnel_flag = 1 }
    else if (t == "--tunnel-max-connections" && i < na) { tunnel_max = toks[++i]; has_service_flags = 1 }
    else if (index(t, "--tunnel-max-connections=") == 1) { tunnel_max = substr(t, 26); has_service_flags = 1 }
    else if (t == "--tunnel-idle-secs" && i < na) { tunnel_idle = toks[++i]; has_service_flags = 1 }
    else if (index(t, "--tunnel-idle-secs=") == 1) { tunnel_idle = substr(t, 20); has_service_flags = 1 }
   }
   tunnel_disabled = 0
   if (tunnel_env == "false" || tunnel_env == "0" || tunnel_env == "no") tunnel_disabled = 1
   if (has_service_flags && !has_tunnel_flag) tunnel_disabled = 1
   printf "EXE=%s\n", exe
   printf "BIND=%s\n", bind
   printf "PORT=%s\n", port
   printf "IMAGES_DIR=%s\n", images_dir
   printf "DATA_DIR=%s\n", data_dir
   printf "DISCOVERY_PORT=%s\n", discovery_port
   printf "TUNNEL_DISABLED=%d\n", tunnel_disabled
   printf "TUNNEL_MAX=%s\n", tunnel_max
   printf "TUNNEL_IDLE=%s\n", tunnel_idle
  }
 ')
 while IFS= read -r line; do
  [ -n "$line" ] || continue
  k=${line%%=*}
  v=${line#*=}
  case "$k" in
   EXE) existing_exe=$v ;;
   BIND) [ -z "$v" ] || cfg_bind=$v ;;
   PORT) [ -z "$v" ] || cfg_port=$v ;;
   IMAGES_DIR) cfg_images_dir=$v ;;
   DATA_DIR) cfg_data_dir=$v ;;
   DISCOVERY_PORT) cfg_discovery_port=$v ;;
   TUNNEL_DISABLED) cfg_tunnel_disabled=$v ;;
   TUNNEL_MAX) cfg_tunnel_max=$v ;;
   TUNNEL_IDLE) cfg_tunnel_idle=$v ;;
  esac
 done <<EOF
$parsed
EOF
 use_existing=0
 case "$existing_exe" in
  "$stage"/*|"") use_existing=0 ;;
  /*)
   if [ -e "$existing_exe" ] || [ -L "$existing_exe" ]; then
    resolved_exe=$(readlink -f "$existing_exe" 2>/dev/null || printf '%s' "$existing_exe")
    [ -z "$resolved_exe" ] || existing_exe="$resolved_exe"
   fi
   existing_dir=$(dirname "$existing_exe")
   if [ -f "$existing_exe" ] || { [ -n "$cfg_data_dir" ] && [ -d "$cfg_data_dir" ]; } || [ -d "$existing_dir/config" ]; then
    use_existing=1
   fi
   ;;
 esac
 if [ "$use_existing" = 1 ]; then
  deploy_action=updated
  target_exe="$existing_exe"
  app=$(dirname "$target_exe")
 else
  deploy_action=installed
  app="$default_app"
  target_exe="$default_app/cangling-update"
  cfg_bind=0.0.0.0
  cfg_port=5400
  cfg_images_dir=""
  cfg_data_dir=""
  cfg_discovery_port=""
  cfg_tunnel_disabled=0
  cfg_tunnel_max=""
  cfg_tunnel_idle=""
 fi
fi
case "$cfg_bind" in ""|127.*|localhost|::1|"[::1]") cfg_bind=0.0.0.0 ;; esac
case "$cfg_port" in
 ""|*[!0-9]*) cfg_port=5400 ;;
 *) if [ "$cfg_port" -lt 1 ] || [ "$cfg_port" -gt 65535 ]; then cfg_port=5400; fi ;;
esac
if [ -n "$cfg_data_dir" ]; then
 config_dir="$cfg_data_dir"
else
 config_dir="$app/config"
fi
mkdir -p "$app" "$config_dir"
case "$app" in
 /bin|/sbin|/usr/bin|/usr/sbin|/usr/local/bin|/usr/local/sbin) backup_base="$config_dir/backups" ;;
 *) backup_base="$app/backups" ;;
esac
mkdir -p "$backup_base"
backup="$backup_base/worker-deploy-$job"
mkdir -p "$backup"; chmod 700 "$backup"
was_active=0; systemctl is-active --quiet cangling-update && was_active=1 || true
was_enabled=0; systemctl is-enabled --quiet cangling-update && was_enabled=1 || true
[ ! -f "$target_exe" ] || cp -p "$target_exe" "$backup/cangling-update"
[ ! -f "$unit" ] || cp -p "$unit" "$backup/service"
changed=0
bin_link_moved=0
firewall_runtime_added=0
firewall_permanent_added=0
rollback() {
 status=$?
 if [ "$status" != 0 ] && [ "$changed" = 1 ]; then
  systemctl stop cangling-update >/dev/null 2>&1 || true
  if [ -f "$backup/cangling-update" ]; then cp -p "$backup/cangling-update" "$app/.rollback-$job"; mv -f "$app/.rollback-$job" "$target_exe"; else rm -f "$target_exe"; fi
  if [ "$bin_link_moved" = 1 ] && [ -f "$backup/usr-local-bin" ]; then rm -f "$bin_link"; cp -p "$backup/usr-local-bin" "$bin_link"; fi
  if [ -f "$backup/service" ]; then cp -p "$backup/service" "$unit"; else rm -f "$unit"; fi
  if [ -f "$backup/config/cangling.db" ]; then rm -f "$config_dir/cangling.db-wal" "$config_dir/cangling.db-shm"; fi
  if [ -d "$backup/config" ]; then cp -Rp "$backup/config/." "$config_dir/"; fi
  if [ "$firewall_runtime_added" = 1 ]; then firewall-cmd --remove-port="$cfg_port/tcp" >/dev/null 2>&1 || true; fi
  if [ "$firewall_permanent_added" = 1 ]; then firewall-cmd --permanent --remove-port="$cfg_port/tcp" >/dev/null 2>&1 || true; fi
  systemctl daemon-reload >/dev/null 2>&1 || true
  if [ "$was_enabled" = 0 ]; then systemctl disable cangling-update >/dev/null 2>&1 || true; fi
  if [ "$was_active" = 1 ]; then systemctl start cangling-update >/dev/null 2>&1 || true; fi
  echo "安装失败，已尝试恢复原服务；备份位于 $backup" >&2
 fi
 rm -f "$app/.worker-$job" "$app/.rollback-$job"
 rm -rf -- "$stage"
 exit "$status"
}
trap rollback EXIT
install -m 0755 "$stage/candidate" "$app/.worker-$job"
changed=1
systemctl stop cangling-update >/dev/null 2>&1 || { [ "$was_active" = 0 ] || exit 1; }
mkdir -p "$backup/config"
find "$config_dir" -maxdepth 1 -type f -exec cp -p {} "$backup/config/" \;
mv -f "$app/.worker-$job" "$target_exe"
if [ -e "$bin_link" ] && [ ! -L "$bin_link" ]; then
 canon_link=$(readlink -f "$bin_link" 2>/dev/null || printf '%s' "$bin_link")
 canon_target=$(readlink -f "$target_exe" 2>/dev/null || printf '%s' "$target_exe")
 if [ "$canon_link" != "$canon_target" ]; then
  cp -p "$bin_link" "$backup/usr-local-bin"
  rm -f "$bin_link"
  bin_link_moved=1
 fi
fi
set -- --bind "$cfg_bind" --port "$cfg_port" --role worker --master "$master" --cluster-token "$token"
[ -z "$cfg_images_dir" ] || set -- "$@" --images-dir "$cfg_images_dir"
[ -z "$cfg_data_dir" ] || set -- "$@" --data-dir "$cfg_data_dir"
[ -z "$cfg_discovery_port" ] || set -- "$@" --discovery-port "$cfg_discovery_port"
[ -z "$cfg_tunnel_max" ] || set -- "$@" --tunnel-max-connections "$cfg_tunnel_max"
[ -z "$cfg_tunnel_idle" ] || set -- "$@" --tunnel-idle-secs "$cfg_tunnel_idle"
if [ "$cfg_tunnel_disabled" = 1 ]; then
 CANGLING_TUNNEL_ENABLED=false "$target_exe" "$@" install-service >/dev/null
else
 "$target_exe" "$@" install-service >/dev/null
fi
if command -v firewall-cmd >/dev/null 2>&1 && systemctl is-active --quiet firewalld; then
 if ! firewall-cmd --permanent --query-port="$cfg_port/tcp" >/dev/null; then firewall-cmd --permanent --add-port="$cfg_port/tcp" >/dev/null; firewall_permanent_added=1; fi
 if ! firewall-cmd --query-port="$cfg_port/tcp" >/dev/null; then firewall-cmd --add-port="$cfg_port/tcp" >/dev/null; firewall_runtime_added=1; fi
fi
systemctl is-active --quiet cangling-update || systemctl restart cangling-update
systemctl is-active --quiet cangling-update
attempt=0
while [ ! -s "$config_dir/node-id" ]; do
 attempt=$((attempt + 1))
 [ "$attempt" -lt 30 ] || { echo '服务启动后未生成节点 ID，请检查服务日志' >&2; exit 1; }
 systemctl is-active --quiet cangling-update
 sleep 1
done
printf 'CK_ACTION=%s\n' "$deploy_action"
printf 'CK_TARGET=%s\n' "$target_exe"
printf 'CK_PORT=%s\n' "$cfg_port"
printf 'CK_NODE_ID=%s\n' "$(cat "$config_dir/node-id")"
"#
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::unix::fs::PermissionsExt};
    #[test]
    fn validates_reachable_master_urls_and_preserves_custom_ports() {
        assert_eq!(
            master_url("http://10.0.0.140:4300/").unwrap(),
            "http://10.0.0.140:4300"
        );
        assert_eq!(
            master_url("http://[2001:db8::1]:5400/update/").unwrap(),
            "http://[2001:db8::1]:5400/update"
        );
        for url in [
            "https://10.0.0.1:5400",
            "http://localhost:5400",
            "http://127.1.2.3:5400",
            "http://[::1]:5400",
            "http://0.0.0.0:5400",
            "http://root:password@10.0.0.1",
            "http://10.0.0.1?token=x",
        ] {
            assert!(master_url(url).is_err(), "{url}");
        }
    }
    fn sandbox(fail: bool, existing: &str) -> (PathBuf, std::process::Output) {
        let dir =
            std::env::temp_dir().join(format!("cangling-worker-test-{}", uuid::Uuid::new_v4()));
        let app = dir.join("app");
        let stage = dir.join("stage");
        let bin = dir.join("bin");
        for p in [&app, &stage, &bin] {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::create_dir_all(app.join("config")).unwrap();
        std::fs::write(app.join("config/keep"), "original-config").unwrap();
        std::fs::write(app.join("cangling-update"), "original-binary").unwrap();
        std::fs::write(dir.join("service"), "original-service").unwrap();
        let candidate = r#"#!/bin/sh
if [ "$1" = version ]; then echo v1.2.3; exit 0; fi
printf '%s\n' "$0" > "$WORKER_TEST_DIR/invoked_exe"
printf '%s\n' "$*" > "$WORKER_TEST_DIR/invoked_args"
if [ "$WORKER_TEST_FAIL" = 1 ]; then echo 'injected installation failure' >&2; exit 9; fi
cfg=""
prev=""
for a in "$@"; do
 if [ "$prev" = "--data-dir" ]; then cfg="$a"; prev=""; continue; fi
 case "$a" in --data-dir) prev="--data-dir";; --data-dir=*) cfg="${a#--data-dir=}";; esac
done
if [ -z "$cfg" ]; then cfg="$(dirname "$0")/config"; fi
mkdir -p "$cfg"
if [ ! -s "$cfg/node-id" ]; then
 printf 'c90cac38-d694-4d27-8bce-b5f23784c7d7\n' > "$cfg/node-id"
fi
"#;
        std::fs::write(stage.join("candidate"), candidate).unwrap();
        let checksum = format!("{:x}", Sha256::digest(candidate.as_bytes()));
        let systemctl = r#"#!/bin/sh
case "$1" in
 show)
  case "$3" in
   ExecStart) printf '%s\n' "$WORKER_TEST_EXEC";;
   Environment) printf '%s\n' "${WORKER_TEST_ENV:-}";;
  esac
  exit 0;;
 is-active) test -f "$WORKER_TEST_APP/active"; exit $?;;
 is-enabled) exit 1;;
 start|restart) touch "$WORKER_TEST_APP/active";;
 stop) rm -f "$WORKER_TEST_APP/active";;
esac
exit 0
"#;
        std::fs::write(bin.join("systemctl"), systemctl).unwrap();
        std::fs::set_permissions(
            bin.join("systemctl"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let script = install_script(
            stage.to_str().unwrap(),
            "http://10.0.0.1:4300",
            "test-cluster-token",
            "test-job",
            "1.2.3",
            &checksum,
        )
        .replace(
            "default_app=/opt/cangling-update",
            &format!("default_app={}", quote(app.to_str().unwrap())),
        )
        .replace(
            "unit=/etc/systemd/system/cangling-update.service",
            &format!("unit={}", quote(dir.join("service").to_str().unwrap())),
        )
        .replace(
            "bin_link=/usr/local/bin/cangling-update",
            &format!(
                "bin_link={}",
                quote(dir.join("usr-local-bin-cangling-update").to_str().unwrap())
            ),
        );
        let mut c = std::process::Command::new("sh");
        c.arg("-s")
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("WORKER_TEST_DIR", &dir)
            .env("WORKER_TEST_APP", &app)
            .env("WORKER_TEST_FAIL", if fail { "1" } else { "0" })
            .env("WORKER_TEST_EXEC", existing)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        (dir, output)
    }
    #[test]
    fn installer_executes_from_private_upload_and_preserves_config() {
        let (dir, out) = sandbox(false, "");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("CK_NODE_ID="));
        assert_eq!(
            std::fs::read_to_string(dir.join("app/config/keep")).unwrap(),
            "original-config"
        );
        assert!(!dir.join("stage").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn failed_install_restores_binary_unit_and_config() {
        let (dir, out) = sandbox(true, "");
        assert!(!out.status.success());
        assert_eq!(
            std::fs::read_to_string(dir.join("app/cangling-update")).unwrap(),
            "original-binary"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("service")).unwrap(),
            "original-service"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("app/config/keep")).unwrap(),
            "original-config"
        );
        assert!(!dir.join("stage").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn installer_rejects_existing_master_and_other_cluster_workers() {
        for exec in [
            "/opt/cangling-update/cangling-update --role master",
            "/opt/cangling-update/cangling-update --role worker --cluster-token other",
        ] {
            let (dir, out) = sandbox(false, exec);
            assert!(!out.status.success());
            assert_eq!(
                std::fs::read_to_string(dir.join("app/cangling-update")).unwrap(),
                "original-binary"
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
    #[test]
    fn installer_updates_custom_install_dir_and_custom_data_dir_in_place() {
        let base =
            std::env::temp_dir().join(format!("cangling-custom-dir-{}", uuid::Uuid::new_v4()));
        let custom_app = base.join("custom-install");
        let custom_data = base.join("custom-data");
        let custom_images = base.join("custom-images");
        std::fs::create_dir_all(&custom_app).unwrap();
        std::fs::create_dir_all(&custom_data).unwrap();
        std::fs::create_dir_all(&custom_images).unwrap();
        let custom_exe = custom_app.join("cangling-update-linux-amd64");
        std::fs::write(&custom_exe, "old-custom-binary").unwrap();
        std::fs::write(custom_data.join("cangling.db"), "existing-sqlite").unwrap();
        std::fs::write(
            custom_data.join("node-id"),
            "11111111-2222-4333-8444-555555555555\n",
        )
        .unwrap();
        let exec = format!(
            "{{ path={} ; argv[]={} --bind 127.0.0.1 --port 5412 --images-dir {} --data-dir {} --role standalone ; ignore_errors=no }}",
            custom_exe.display(),
            custom_exe.display(),
            custom_images.display(),
            custom_data.display()
        );
        let (dir, out) = sandbox(false, &exec);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("CK_ACTION=updated"), "{stdout}");
        assert!(
            stdout.contains(&format!("CK_TARGET={}", custom_exe.display())),
            "{stdout}"
        );
        assert!(
            stdout.contains("CK_NODE_ID=11111111-2222-4333-8444-555555555555"),
            "{stdout}"
        );
        // Custom binary updated in place; default /opt/cangling-update binary untouched
        assert!(std::fs::read_to_string(&custom_exe)
            .unwrap()
            .contains("v1.2.3"));
        assert_eq!(
            std::fs::read_to_string(dir.join("app/cangling-update")).unwrap(),
            "original-binary"
        );
        assert_eq!(
            std::fs::read_to_string(custom_data.join("cangling.db")).unwrap(),
            "existing-sqlite"
        );
        let invoked_args = std::fs::read_to_string(dir.join("invoked_args")).unwrap();
        assert!(
            invoked_args.contains("--bind 0.0.0.0 --port 5412 --role worker"),
            "{invoked_args}"
        );
        assert!(
            invoked_args.contains(&format!("--data-dir {}", custom_data.display())),
            "{invoked_args}"
        );
        assert!(
            invoked_args.contains(&format!("--images-dir {}", custom_images.display())),
            "{invoked_args}"
        );
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(base).unwrap();
    }
    #[test]
    fn installer_falls_back_to_fresh_install_when_stale_unit_points_to_missing_files() {
        let missing_exec =
            "{ path=/nonexistent-cangling-dir/cangling-update ; argv[]=/nonexistent-cangling-dir/cangling-update --role standalone ; ignore_errors=no }";
        let (dir, out) = sandbox(false, missing_exec);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("CK_ACTION=installed"), "{stdout}");
        assert!(
            stdout.contains(&format!(
                "CK_TARGET={}",
                dir.join("app/cangling-update").display()
            )),
            "{stdout}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn installer_resolves_symlink_exec_and_cleans_regular_bin_link_conflict() {
        let base =
            std::env::temp_dir().join(format!("cangling-symlink-dir-{}", uuid::Uuid::new_v4()));
        let real_app = base.join("real-app");
        std::fs::create_dir_all(real_app.join("config")).unwrap();
        let real_exe = real_app.join("cangling-update");
        std::fs::write(&real_exe, "old-real-binary").unwrap();
        std::fs::write(
            real_app.join("config/node-id"),
            "22222222-3333-4444-8555-666666666666\n",
        )
        .unwrap();
        let symlink_exe = base.join("linked-cangling-update");
        std::os::unix::fs::symlink(&real_exe, &symlink_exe).unwrap();
        let exec = format!("{} --role standalone", symlink_exe.display());
        let (dir, out) = sandbox(false, &exec);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("CK_ACTION=updated"), "{stdout}");
        assert!(
            stdout.contains(&format!("CK_TARGET={}", real_exe.display())),
            "{stdout}"
        );
        // Symlink itself preserved; target binary updated
        assert!(symlink_exe
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(std::fs::read_to_string(&real_exe)
            .unwrap()
            .contains("v1.2.3"));
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(base).unwrap();
    }
}
