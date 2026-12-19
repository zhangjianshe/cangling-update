# 苍灵更新（cangling-update）

单文件主机升级台：在浏览器里管理本机的 Docker Compose 应用，支持导入镜像、替换 JAR、备份与回滚。

- 一个可执行文件，网页端口默认 **5400**
- 打开即是可配置的首页门户；底部「系统管理」进入 `/console`
- 数据存在程序旁边的 `config/` 目录（SQLite）
- 支持 x86_64 与 ARM64

## 能做什么

1. 首页添加入口卡片（图标、名称、简介），点击跳转到对应地址；可上传图片或 MP4 作为背景
2. 把本机某个 Compose 目录登记为「项目」
3. 上传 `docker save` 出来的 `.tar` / `.tar.gz` / `.tgz`，执行 `docker load`，并把镜像打成 `:latest`
4. 上传 `.jar`，按 compose 里的挂载文件名覆盖（例如 `./jars/cis-server-1.0.0.jar`），再强制重建对应服务；也可「替换并重启」只覆盖文件不备份
5. 每次升级前用 **Git 全量备份** 项目目录（含 PostGIS 等数据目录；相同文件只存一份，并单独记下权限/属主），可回滚。备份前请先停止应用，页面会提示并默认先 `compose down`
6. 登录保护；2 小时无操作自动退出
7. 对正在运行的容器打开 **xterm 终端**（`docker compose exec`），并按容器查看日志
8. 在 Compose 面板里在线编辑 `docker-compose.yml`，并单独管理该文件的历史版本；若项目目录有 `.env`，可同样编辑环境变量
9. **数据库管理**：选择正在运行的容器（当前仅 postgres），浏览 schema / 表 / 视图，分页查看数据，或执行 SQL
10. **集群镜像管理**：浏览、上传离线镜像包，查看各节点的 k3s/containerd 镜像，并将镜像包导入所选节点
11. **K3s 资源管理**：浏览命名空间、节点、工作负载、网络、配置和存储资源，查看 YAML、事件与 Pod 日志，并执行滚动重启、扩缩容和 Pod 重建
12. **Nginx 流量统计**：增量读取指定日志目录，每半小时汇总请求、流量、状态码、客户端 IP、URL 与后端分布到 SQLite，并在控制台绘图

### Nginx 流量统计

在控制台顶部进入「流量」，打开「配置」，指定 Nginx 日志目录并启用自动统计。程序在每小时 15 分、45 分读取 `access.log` 及其未压缩轮转文件（`access.log-*` / `access.log.*`），自动排除 `monitor_access.log` 和 `.gz`，通过设备号、inode、读取偏移和残行断点续采，可识别日志轮转并避免重复扫描。读取采用 8 MiB 分块并逐批提交 SQLite，不会把整个大日志载入内存。首次启用时可导入已有日志，也可以选择从当前文件末尾开始。

统计数据写入 `config/cangling.db`，以本机时区的半小时为时间桶，保存请求次数、响应字节、1XX-5XX、独立客户端 IP、请求耗时、URL 与 `upstream=` 后端分布。页面查询和图表只读取 SQLite，不再重新扫描历史日志。若要展示真实客户端和后端分布，access log 应包含 X-Forwarded-For 字段以及 `upstream=$upstream_addr rt=$request_time`。

部署模板由前置 loadbalance 统一记录访问日志，使用包含 X-Forwarded-For、上游地址、缓存状态和请求/上游耗时的 `cangling` 格式；业务 `cangling-nginx` 配置 `access_log off`，保留 `error_log /var/log/nginx/error.log warn`（警告及更严重级别）。统计只采集 loadbalance 日志，避免同一请求重复计数。此时后端分布显示 loadbalance 的直接上游，即业务 Nginx 地址，不包含业务 Nginx 内部的各服务分布。

应用此模板前，必须确认外部业务请求实际经过 loadbalance。K3s LoadBalancer/hostPort 不应占用 loadbalance 的宿主机入口端口（默认 7800），否则入站流量可能被 NAT 直接转入 K3s，绕过访问日志。迁移已有部署时，应先恢复入口链路并验证 loadbalance 日志持续写入，再关闭业务 Nginx 的访问日志；模板修改不会自动变更已有容器或 ConfigMap。前置代理单独直连 5400 的 `/update` 请求也不会计入 loadbalance 日志。

集群初始化创建使用 host 网络、监听 7800 的 Docker loadbalance；苍灵应用部署成功后，会重新读取 `cangling-nginx` Service 的 ClusterIP 和端口并重载 loadbalance 上游。业务 Nginx 模板显式使用 ClusterIP。应用 YAML 保存/部署校验会拒绝占用宿主机 7800 的 LoadBalancer、externalIPs、nodePort、hostPort 和 hostNetwork 配置，也会拒绝将 `cangling-nginx` 改为外部 Service，避免重新生成绕过 loadbalance 的入口。此校验不限制直接在服务器上执行的 kubectl 命令。

终端维度功能启用前已经被主采集器读过的日志，可用独立脚本安全回填。脚本会暂时关闭自动采集开关，快照主采集器的 inode/偏移游标，在单独的工作数据库中解析普通及 `.gz` 日志，最后只原子替换 `nginx_bucket_devices`；不会重复累计请求量、流量或状态码。日志在回填期间新增的内容仍由主采集器恢复后继续处理。

```bash
python3 tools/backfill_nginx_devices.py \
  --db /mnt/cangling/update/config/cangling.db \
  --log-dir /mnt/cangling/bl_np4_cluster_tengine/nginx/lb_log \
  --rate-mbps 30
```

建议先备份 `cangling.db`。可用 `--dry-run --keep-work-db` 只解析和检查结果，不替换线上终端统计；脚本异常退出时会自动恢复原来的自动采集开关。

## 安装
```bash
  mkdir update
  cd update
  curl -fL -o cangling-update https://github.com/zhangjianshe/cangling-update/releases/download/v0.1.235/cangling-update-linux-amd64
  chmod +x cangling-update
  ./cangling-update install-service
  # 访问地址 http://localhost:5400
```

发布文件是 **musl 静态链接**，不依赖主机 glibc，可在 Ubuntu 20.04 / Debian 11 等老系统上运行。若出现 `GLIBC_2.39 not found`，说明这份二进制是在较新系统上动态链接的 gnu 构建，请改用上面的 Releases 文件，或在本仓库执行 `make x86` 后把产物拷过去。

## 编译

需要本机已安装 Rust，以及 `docker`（导入镜像、操作 compose 时使用）。

```bash
# 本机架构（动态链接当前系统 glibc，只能在同代或更新的 glibc 上跑）
cargo build --release
# 产物：target/release/cangling-update

# x86_64 静态 musl（推荐拷到其它机器；需 musl-tools）
sudo apt install musl-tools
make x86
# 产物：target/x86_64-unknown-linux-musl/release/cangling-update

# ARM64 静态 musl（需 musl 交叉链接器；GitHub Actions 会编）
make arm64
```

建议把 musl 产物拷到固定目录再运行或安装服务，不要长期用 `target/debug/`，也不要把本机 `target/release/`（gnu）拷到 glibc 更旧的主机。

苍灵应用部署模板包含 `cangling-broker-external` LoadBalancer Service，默认对外开放 TCP 7500，供其他集群通过节点地址连接；仅暴露 broker 端口，并随 broker 端口配置调整。K3s 需启用 ServiceLB，其他 Kubernetes 环境需提供 LoadBalancer 实现。

### GitHub Actions 发布

仓库已配置 `.github/workflows/release.yml`，用 musl 静态编译：

| 文件 | 架构 |
|---|---|
| `cangling-update-linux-amd64` | x86_64 |
| `cangling-update-linux-arm64` | ARM64 |
| 对应的 `.sha256` | 校验和 |

- 开 PR 或手动 Run workflow：在 Actions 里下载构建产物
- `./release.sh` 推送 `v*` 标签后，自动发布到 GitHub Releases（同一 commit 不会因再推 main 编第二次）：

```bash
./release.sh          # 0.1.0 -> 0.1.1，提交并推送 tag
./release.sh minor    # 0.1.3 -> 0.2.0
./release.sh --dry-run
```

## 运行

```bash
./cangling-update
# 浏览器打开 http://<主机>:5400
# 若已安装为系统服务，则只打印访问地址后退出

./cangling-update hostinfo
# 在程序目录写入 info.md（软件版本与路径、本机 IP、项目列表、磁盘、内存、CPU/GPU）
# 指定路径：./cangling-update hostinfo -o /tmp/info.md
# 保存一段备注，之后命令和 API 都在最后显示（空字符串清除）：
./cangling-update hostinfo --note '机房：A3；负责人：张三'

sudo ./cangling-update fix-k3s
# 若已安装 k3s：在 /var/lib/rancher/k3s/server/manifests/ 写入 traefik-config.yaml
# 把 Traefik HTTP/HTTPS 默认入口改为 8020 / 8443，然后重启 Traefik；
# 同时检查 /root/.kube/config，缺失则从 /etc/rancher/k3s/k3s.yaml 拷贝；未安装 k3s 时只打印提示

# 终端彩色查看（仅限本机 / localhost，无需登录；远程访问需先登录）
curl -s http://localhost:5400/hostinfo
curl -s http://localhost:5400/hostinfo.md | glow -
curl -s 'http://localhost:5400/hostinfo?color=0'   # 无颜色
```

常用参数：

| 参数 / 环境变量 | 默认 | 说明 |
|---|---|---|
| `--bind` / `CANGLING_BIND` | `0.0.0.0` | 监听地址 |
| `--port` / `CANGLING_PORT` | `5400` | 监听端口 |
| `--images-dir` / `CANGLING_IMAGES_DIR` | `/opt/cangling/images` | 离线容器镜像包目录 |
| `--data-dir` / `CANGLING_HOME` | `<程序目录>/config` | 数据目录 |
| `--role` / `CANGLING_ROLE` | `standalone` | 集群角色：standalone / master / worker |
| `--master` / `CANGLING_MASTER` | （无） | master 地址（worker 角色用）；不填则 UDP 广播发现 |
| `--cluster-token` / `CANGLING_CLUSTER_TOKEN` | （无） | 集群共享令牌（master/worker 必须一致） |
| `--discovery-port` / `CANGLING_DISCOVERY_PORT` | `5401` | UDP 发现端口 |

```bash
./cangling-update --bind 0.0.0.0 --port 5400
./cangling-update --data-dir /var/lib/cangling-update
```

## 集群（多节点）

同一个可执行文件可以组成「主节点 + 工作节点」的集群：主节点收集各节点信息（主机名、IP、磁盘/内存/CPU/GPU、软件、项目列表），网页控制台顶部“主机节点”模块可查看节点在线状态与每台主机的信息。主节点启动后也会把自己登记进节点列表并保持在线。

- 所有节点使用**相同的 `--cluster-token`**（机器间认证，与网页登录账号无关）。
- 新节点注册到主节点、或从离线恢复在线时，主节点会自动把本机账号推送给它，使各节点保持同一套登录账号密码（详见「登录与忘记密码」）。
- 工作节点每 15 秒向主节点发一次心跳，45 秒无心跳判定为离线；完整主机信息在注册时采集、之后每 5 分钟刷新一次。
- 工作节点注册或心跳时，主节点比较双方的 `cangling-update` 版本。若工作节点更旧，按对方架构（x86_64 / ARM64）从本机 `updates/` 取出对应二进制，工作节点下载、替换后重启。不降级。
- 工作节点不填 `--master` 时，通过 **UDP 广播**（端口 `5401`，可用 `--discovery-port` 修改）自动发现主节点；广播里只携带令牌哈希，不发送令牌明文。子网屏蔽广播时请显式指定 `--master`。

```bash
# 主节点
./cangling-update --role master --cluster-token '共享口令'

# 工作节点（自动发现主节点）
./cangling-update --role worker --cluster-token '共享口令'

# 工作节点（显式指定主节点）
./cangling-update --role worker --cluster-token '共享口令' --master http://主节点IP:5400
```

> master / worker 角色必须设置令牌，否则拒绝启动。节点身份保存在各节点数据目录的 `node-id` 文件中，重启后保持不变。

### K3s 资源管理

控制台顶部的“K3s 资源”模块使用主节点本机的 `k3s kubectl` 管理集群；“主机节点”作为独立一级模块管理 cangling-update 节点。当前支持命名空间、节点、Pod、Deployment、StatefulSet、DaemonSet、Job、CronJob、Service、Ingress、ConfigMap、PVC、PV 和 StorageClass。

资源详情中可以查看只读 YAML、关联事件和 Pod 日志。运维操作限制为工作负载滚动重启、Deployment/StatefulSet 扩缩容以及删除 Pod；不提供任意命令和在线 YAML 写入。程序必须运行在安装了 k3s server、且有权访问集群的主机上。

控制台“镜像”模块默认读取 `/opt/cangling/images` 中的 `.tar`、`.tar.gz` 和 `.tgz`，也可在页面或启动参数中指定其它绝对目录。主节点通过流式传输把所选镜像包发送到在线节点，并执行 `k3s ctr images import`；各节点需已安装 k3s，服务进程需有权读取目录和访问 k3s/containerd。

#### 外部程序打包和分发镜像

登录主节点控制台，在“镜像 → 接口集成”点击“生成令牌”，将仅显示一次的令牌保存到 CIS 的集成配置。这些接口使用 `Authorization: Bearer <集成令牌>`。令牌由服务签发，仅在本机数据库保存 SHA-256，持续有效直至重新生成或撤销。令牌只可访问镜像集成接口，不能用作控制台登录；原 `CANGLING_IMAGE_API_TOKEN` 环境变量不再用于认证。参与远程导出和导入的工作节点需要运行支持这些接口的版本。

`tar_path` 接受主节点上服务进程有权限访问的任意 `.tar` 绝对路径。打包时自动创建所需的父目录。API 导出的包即使写入自动部署监控目录，也由分发接口触发导入。

| 方法和路径 | 请求 |
| --- | --- |
| `POST /api/v1/images/export` | `{"images":["registry.example/broker:1.4.0","registry.example/map:2.3.1"],"tar_path":"/opt/cangling/image-exports/release.tar"}` |
| `POST /api/v1/images/distribute` | `{"tar_path":"/opt/cangling/image-exports/release.tar","targets":{"mode":"all"}}` |
| `GET /api/v1/jobs/{job_id}` | 使用同一个集成令牌查询任务 |

打包可传 `source_node_id` 指定已登记的工作节点，默认从主节点导出。省略 `platforms` 时使用源节点平台。显式指定平台时使用 `["linux/amd64"]`、`["linux/arm64"]` 或两者。导出先检查源节点的本地镜像和各平台的完整内容，仅拉取缺失的镜像或平台，再生成一个多镜像 TAR。Harbor 认证复用源节点 `/etc/rancher/k3s/registries.yaml` 的对应仓库配置，证书和镜像站复用 K3s 生成的 containerd `certs.d`。集成令牌仅用于 API 认证。

两个 POST 都需要 `Idempotency-Key`。首次提交返回 HTTP 202 和 `status_url`。查询结果的 `status` 为 `succeeded`、`partial_success` 或 `failed` 时任务结束。打包成功后，将返回的 `tar_path` 传给分发接口。分发也可用 `"targets":{"mode":"selected","node_ids":["<节点 ID>"]}` 指定目标。分发详情包含逐节点状态和传输字节数。

外部分发只从主节点的 TAR 导入，不访问镜像仓库。主节点和工作节点均通过 `k3s ctr -n k8s.io images list` 和 `images check` 核对引用、OCI 索引或对应平台的清单摘要及本地内容完整性。完全匹配时跳过导入，缺少可比摘要的 Docker TAR 会重新导入。传输或校验下载文件失败时自动重传一次。导入后若镜像尚未就绪，会等待同步并复查，必要时使用本地 TAR 再导入一次。

新导入和已存在的目标镜像都会尝试设置 `io.cri-containerd.pinned=pinned`，以防 kubelet 自动回收。仍可手动删除旧版本以释放空间。防回收标签未能确认时，节点结果会包含 `warning`，不影响已确认的导入结果。主节点和工作节点都需要升级才能使用新逻辑。

请求超时后，以同一幂等键和相同参数重试。补发失败节点时沿用原 TAR 路径，使用新幂等键并选择需要补发的节点。主节点重启会保留任务结果，并将尚未完成的操作标记为中断。损坏的任务记录会单独标记为恢复失败。

工作节点使用 `--images-dir` 对应目录下的 `.image-api-staging` 暂存导出和下载的 TAR。同一节点的镜像写入按顺序执行，其他节点的传输和导入可以继续。

主节点在程序目录下同时保存两份升级二进制（x86_64 与 ARM64 工作节点各用各的）：

```text
cangling-update                      # 主节点正在运行的程序
updates/
  cangling-update-linux-amd64        # x86_64
  cangling-update-linux-arm64        # ARM64
```

主节点启动时会把**正在运行的本机架构**程序写入对应槽位。另一架构需要另外准备，否则该架构的工作节点无法自动升级：

```bash
# 有网：一次下载两个架构（同时替换本机正在运行的程序）
./cangling-update update

# 离线：把另一架构的二进制拷进 updates/，或
./cangling-update update --import /path/to/cangling-update-linux-arm64
```

### 数据初始化

控制台「运行 → 数据初始化」提供离线图层组、全球 ETOPO DEM、cl-base 基础数据库和行政区划数据库初始化。
图层组与 DEM 从相邻 `cangling-repo/apps/initial-data/ai-china` 读取，DEM 源文件逐个校验 SHA-256；
源文件未改变时复用已有发布版本，更新后重新发布 `global-etopo2022`。

行政区划 SQL 来自 `apps/initial-data/sys_region_full.zip`，写入 `cis-postgis` 的
`biz.cl.t_sys_region` 和 `cl-base.public.sys_region`。已有记录的表跳过数据导入，
仍检查几何字段的有效 GiST 空间索引；缺失时并发补建，并更新统计信息。
只有部分记录适用的索引、无效索引不会作为完整索引使用；已有有效索引不会重复创建。
页面会在需要补建索引时继续提供初始化按钮。

### 集群初始化（离线）

主节点控制台的「集群」页面提供**初始化集群**按钮：填写集群名称后一键完成各节点基线软件安装。目标集群可完全离线，所有软件包都从主节点的 `repo/cangling-repo/<本机平台>/` 里读取安装脚本执行。

- 主节点：`git`、`samba`、`cifs-utils`、NFS 客户端与服务端（Debian/Ubuntu 为 `nfs-common` + `nfs-kernel-server`，RPM 系为 `nfs-utils`）、`docker`、`k3s-server`、`k9s`，并在安装 k3s 后写入 Traefik 入口端口覆盖（HTTP 8020 / HTTPS 8443），检查 `/root/.kube/config`（缺失则从 `/etc/rancher/k3s/k3s.yaml` 拷贝）。
- 工作节点：`git`、`samba`、`cifs-utils`、NFS 客户端与服务端、`docker`、`k3s-agent`（自动携带 `K3S_URL` / `K3S_TOKEN` 加入集群）。初始化集群和“检查并修复”都会执行同一套 NFS 依赖检查；仅当 `mount.nfs` 与 `exportfs` 均存在时才视为安装完成。
- 各软件对应 `repo/cangling-repo/<平台>/<软件名>/install.sh`（如 `repo/cangling-repo/linux-x86/docker/install.sh`）；安装脚本可通过环境变量 `CANGLING_CLUSTER_NAME`、`K3S_URL`、`K3S_TOKEN` 获取集群信息。
- 主节点会把 k3s 的 node-token（`/var/lib/rancher/k3s/server/node-token`）下发给各工作节点用于加入。

进程需要对 Docker 有权限（加入 `docker` 组，或用 root）。备份/恢复要保留文件属主时，建议用 root 跑。

本程序启动时若 Docker 守护进程还没起来，页面会显示「守护进程未就绪」，此时不能做基线备份或 Compose 操作。Docker 启动后页面会自动恢复，不必重启本程序。已安装过服务的机器请再执行一次 `install-service`，以便开机时先拉起 docker。

### 主机 CIFS / NFS 存储部署

「存储」页面创建主机 CIFS 共享时必须填写专用存储用户名和密码。部署会在共享主机创建同名、不可登录的 OS 用户和 Samba 用户，关闭 guest，并以该用户访问共享目录；禁止使用 `root` 作为存储账号。

挂载到其它节点时，密码写入 `/etc/cangling-update/storage-*.credentials`（目录权限 `0700`、文件权限 `0600`），`/etc/fstab` 只引用凭据文件，不保存明文密码。CIFS 默认使用 SMB3，并设置 `uid=0,gid=0,file_mode=0660,dir_mode=0770`，因此 bind mount 到以 root 运行的容器后可直接读写，而共享主机上实际写文件的仍是专用存储用户。

选择“主机 NFS 共享”时不需要共享名称和账号密码。部署会在共享主机写入 `/etc/exports.d/cangling-<存储ID>.exports`，启动 `nfs-kernel-server`（或 `nfs-server`），并在其它节点以 NFS 挂载共享目录。默认导出选项为 `rw,sync,no_subtree_check,no_root_squash`，也可在高级选项中使用逗号分隔的 NFS 导出选项。共享主机需要预先安装 `nfs-kernel-server`，挂载节点需要 `nfs-common`。

旧版创建的匿名共享需要先在页面补充用户名和密码，再卸载旧挂载并重新部署，才能切换到认证模式。

## 软件仓库（repo）

主节点在可执行文件旁边建立 `repo/` 目录即可启用软件仓库。布局与 **cangling-keeper「软件同步」** 一致，按软件集分子目录：

```text
cangling-update
repo/
  cangling-repo/                # 离线安装包（原 repo-templates / git 仓库）
    kylin-arm/<软件包>/install.sh   # RPM，ARM64
    kylin-x86/<软件包>/...          # RPM，x86_64
    linux-arm/<软件包>/...          # DEB，ARM64
    linux-x86/<软件包>/...          # DEB，x86_64
    windows/<软件包>/...
  np4/                          # 维护中心 Manifest 集
    np4-update/latest/          # cangling-update 自我更新程序
  images/                       # 维护中心镜像/项目模板集
    base-images/latest/linux/all/cangling-zot.tar.gz
```

控制台软件包 Tab 仍按平台展示 `cangling-repo` 下的安装包，并额外列出 `np4`。工作节点升级时优先使用 `np4/np4-update/latest/` 里对应架构的二进制，找不到再回退到 `updates/`。

主节点项目面板没有 Harbor 项目时，会检测 `images/base-images/latest/linux/all/cangling-zot.tar.gz`。模板就绪后可一键安全解压到 `/opt/cangling/cangling-zot`，按本机 `amd64` / `arm64` 架构选择模板内对应的镜像 tar 包执行 `docker load`，然后创建基线快照并启动 Compose；另一架构镜像不会导入，目标目录已经存在时不会覆盖。

`cangling-zot` 项目升级面板提供“检查环境”按钮。该操作以主节点 IP 为 `hub.cangling.cn` 地址，幂等更新本机及所有 k3s 工作节点的 `/etc/hosts`，把项目中的 `ca/cangling-ca.crt` 写入 `/etc/rancher/k3s/cangling-ca.crt`，并在保留其它仓库配置的前提下向 `/etc/rancher/k3s/registries.yaml` 注入 `hub.cangling.cn` mirror 与 CA 配置，随后重启 `k3s` / `k3s-agent`。离线或执行失败的节点会在操作结果中单独列出。

> 离线安装集改为从 `https://soft.cangling.cn:22002` 的网盘目录同步下载，不再依赖 `cangling-repo.git` 或 Git LFS。安装资源页的「资源更新」直接同步网盘，完整校验后替换程序目录旁的 `cangling-repo/`；同步失败保留旧资源。
>
> 本仓库的 `repo-templates/` 只保留安装脚本模板与下载脚本（fetch-*.sh），用于向 cangling-repo 补充新离线包。仍兼容旧布局（平台目录直接放在 `repo/` 下）。

控制台的「软件仓库」页可浏览整个 `repo/`（含 np4 与 cangling-repo）。目录为空时提示用维护中心同步，不再提供克隆按钮。

- `repo/cangling-repo/` 下按系统包格式和 CPU 架构划分平台目录，每个子目录是一个**软件包**（目录内容不限：脚本、镜像包、配置、数据等任意文件）。
- 包内的**安装脚本**（按优先级识别 `install.sh` / `install.bat` / `install.ps1` / `setup.sh` / `setup.bat` / `setup.ps1`）用于「安装」。脚本首行 `#!`，随后连续 `##` 行会被读作包描述。
- 主节点（或单机）控制台可对每个包「下载」（打包为 tar.gz）或「安装」（解压到临时目录后运行安装脚本）。
- **工作节点**的「软件仓库」入口拉取的是**主节点的仓库**：可下载，也可「下载并安装」——先通过机器间接口从主节点取包，再在本机运行安装脚本。「安装」按钮只在包平台与本机平台（按系统包格式和 CPU 架构归入 `kylin-arm` / `kylin-x86` / `linux-arm` / `linux-x86`）匹配时可用。

```bash
mkdir -p repo/cangling-repo/linux-x86/demo
cat > repo/cangling-repo/linux-x86/demo/install.sh <<'EOF'
#!/bin/bash
## 打印一行问候语。
echo "你好，苍灵"
EOF
chmod +x repo/cangling-repo/linux-x86/demo/install.sh
```

## 安装为系统服务

把**当前这份二进制**装成 systemd 服务，工作目录就是程序所在目录：

```bash
sudo ./cangling-update --port 5400 install-service
sudo ./cangling-update --bind 0.0.0.0 --port 80 \
  --role master --cluster-token 'change-me' install-service
sudo ./cangling-update restart
sudo ./cangling-update uninstall-service
```

- `install-service` 会把当前的监听、目录和集群参数完整写入 systemd；再次执行可重新注册运行参数。
- 单元文件：`/etc/systemd/system/cangling-update.service`
- 服务名：`cangling-update`
- 命令链接：`/usr/local/bin/cangling-update` → 当前二进制（卸载服务时删除该符号链接）
- 查看状态：`systemctl status cangling-update`

安装后 `config/` 仍在程序旁边（除非指定了 `--data-dir`）。换新版本时：覆盖二进制，再执行 `restart`。

安装完成后，再次直接运行本程序会打印当前服务的访问地址后退出，不会再启动第二个进程：

```bash
./cangling-update
# 已安装为系统服务，不会在前台再次启动。
# 访问地址：
#   http://127.0.0.1:5400
#   http://<本机IP>:5400
```

### 自我更新

从 [GitHub Releases](https://github.com/zhangjianshe/cangling-update/releases) 检查并下载 **x86_64 与 ARM64** 两份二进制，写入程序目录 `updates/`；本机架构的那份同时覆盖正在运行的 `cangling-update`。**不会**重启 systemd 服务，当前进程继续跑旧文件，下次启动或手动 `restart` 后才用新版本。主节点保存两份，是为了给不同架构的工作节点自动升级。

```bash
./cangling-update update --check    # 只看有没有新版本 / 缺哪份架构
sudo ./cangling-update update       # 下载两份到 updates/，并替换本机程序
sudo ./cangling-update update --import ./cangling-update-linux-arm64   # 离线导入
sudo ./cangling-update restart      # 需要时再重启服务
```

x86_64 对应 `cangling-update-linux-amd64`，ARM64 对应 `cangling-update-linux-arm64`。从 GitHub 下载时需要本机能访问 GitHub，并安装 `curl` 或 `wget`。走代理时请带 `http://`：

```bash
https_proxy=http://10.1.1.2:7890 sudo -E ./cangling-update update
# 或
sudo ./cangling-update update --proxy http://10.1.1.2:7890
```

## 首次使用

1. 打开 `http://<主机>:5400`，进入可配置的首页门户（底部固定「系统管理」，指向 `/console`）
2. 点「编辑首页」或「初始化」完成**管理员初始化**（用户名 2–32 位字母数字；密码遵循下文的密码策略），之后可添加入口、上传背景图或 MP4
3. 点底部「系统管理」进入 Docker Compose 升级台；右上角可退出
4. **新建项目**，填写名称、说明（会出现在左侧项目列表里）和本机**绝对路径**，目录里必须有：
   - `docker-compose.yml` / `docker-compose.yaml` / `compose.yml` / `compose.yaml`

创建项目时默认会打一份 **v1 全量基线快照**（含数据库数据目录，可能很大，页面会显示备份进度）。请先停止应用；默认会先执行 Compose Down，备份完成后再启动。

如果登记的是已经运行且数据量很大的应用，可以勾选“首次基线仅备份 Compose 文件”。该模式只保存检测到的 `docker-compose.yml` / `docker-compose.yaml` / `compose.yml` / `compose.yaml`，不会停止 Compose，也不会复制数据库或其他数据目录。恢复这类基线时只覆盖对应 Compose 文件，绝不会删除目录中的其他文件；恢复前仍会创建一次全量安全快照，以便撤销操作。

如果首次备份失败或进程中断，磁盘上可能留下没有项目记录的 `config/backups/<编号>/`。首页和「新建项目」页会列出这些残留，可在页面上清理。

### 通过 Nginx 路径前缀访问

门户和控制台会根据浏览器当前页面地址自动推导 API、上传、媒体、字体、动态脚本和
WebSocket 地址，因此服务端无需配置路径前缀。例如，将根路径服务发布到
`/update/`：

```nginx
location = /update {
    absolute_redirect off;
    return 308 /update/;
}

location ^~ /update/ {
    proxy_pass http://cangling-update:5400/;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection $connection_upgrade;
    proxy_set_header Host $http_host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
}
```

`proxy_pass` 末尾的 `/` 用于在转发前去掉 `/update/`。精确匹配和
`absolute_redirect off` 可确保访问 `/update` 时返回相对重定向，不会丢失代理对外使用的
非标准端口。访问入口分别为 `/update/` 和 `/update/console`。

页面也允许宿主页面在应用脚本执行前设置
`window.CANGLING_UPDATE_BASE_PATH = "/update"` 来覆盖自动检测结果。

WebSocket TCP 隧道入口同时支持无前缀的 `/api/tunnel/ws` 和单段路径前缀
（例如 `/update/api/tunnel/ws`）。因此即使上游代理保留 `/update`，隧道的
Ed25519 公钥认证仍能正常工作；签名规范路径始终为 `/api/tunnel/ws`。

## 升级

### 镜像包

1. 在构建机：`docker save 镜像:标签 | gzip > app.tar.gz`
2. 在页面上传一个或多个 `.tar` / `.tar.gz` / `.tgz`
3. 服务端 `docker load`，再把载入的镜像打成同名 `:latest`
4. 勾选「完成后启动整个 Compose」则执行 `docker compose up -d --remove-orphans`

compose 里请写 `:latest`（或升级后会打上的那个名字），这样新镜像才会被用到。

**替换并重启**（不备份）：同样上传镜像包或 JAR，只 `docker load` / 覆盖挂载文件并重启容器，不打目录快照、不写入版本列表。有镜像包时执行 `docker compose up -d --force-recreate --remove-orphans`，只有 JAR 时只强制重建用到该 JAR 的服务再 `compose up`。

### JAR 包

适用于把 JAR 挂进容器的应用，例如：

```yaml
cis-server:
  image: hub.example/gdal-base:v4
  volumes:
    - ./jars/cis-server-1.0.0.jar:/app/app.jar:ro
  command: ["java", "-jar", "/app/app.jar"]
```

上传的文件名必须与挂载文件名一致（如 `cis-server-1.0.0.jar`）。系统会覆盖该路径，然后：

```bash
docker compose up -d --force-recreate --remove-orphans <用到该 JAR 的服务>
docker compose up -d --remove-orphans
```

先强制重建 JAR 服务，再把整个 Compose 栈拉起来。备份前若执行了 Compose Down，PostGIS、broker 等其它容器也会一并启动。

镜像包和 JAR 可以同一次上传。对不上挂载名时，文件会落到项目下的 `jars/`（若存在），但不会自动重建服务。

## 版本与回滚

苍灵更新的 **v1 / v2 / v3** 是本系统的操作序号，和镜像 tag、JAR 文件名里的版本号没有对应关系。

| 类型 | 含义 |
|---|---|
| 基线 | 新建项目时的目录快照 |
| 升级 | 一次导入镜像或 JAR |
| 回滚前快照 | 点「恢复」时，先给当前线上目录再打一份保险 |

版本列表里每一行会显示：

- **当前应用**：现在线上 Compose 目录的体积（跳过 `.git`、`lost+found`）
- **备份目录**：该版本自己的备份文件夹（`tree.gitref` / tar、当时上传的镜像包和 JAR）

Git 对象在项目级的 `repo.git` 里跨版本去重，体积单独标在标题旁，不算进某一行的「备份目录」。

恢复某版本时：先自动备份当前目录，再从 Git 快照检出该版本（并写回权限/属主），必要时重新 `docker load` 当时保存的镜像包，并重建 JAR 相关服务。旧版 tar.gz 备份仍可恢复。

进行中的恢复/升级不能重复点击。

## 容器终端与日志

项目页的 Compose 服务表里：

- **日志**：打开该服务最近约 500 行日志（`docker compose logs`），可刷新。支持 ANSI 颜色、粗体、斜体、暗色（如 tracing / mqtt 日志）。日志字体与终端相同，为 **Iosevka Term**。
- **终端**：仅运行中的服务可点。弹出 xterm.js 窗口，通过 WebSocket 进入容器（默认 `/bin/sh`）。可在里面执行命令；关闭窗口即断开。没有 shell 的镜像会失败。终端字体为 **Iosevka Term**（已内置 Regular/Bold；本机若已安装同名字体则优先用本机的）。
- **重启**：只重启这一行对应的服务（`docker compose restart <服务>`），其它容器不动。顶部「启动」执行 `docker compose up -d --remove-orphans`；顶部「重启」执行 `docker compose up -d --force-recreate --remove-orphans`，会清掉 compose 文件里已经不存在的服务。点启动 / 重启 / 停止后按钮会立刻变成「…中」并提示正在执行，完成后刷新服务表。

Compose 面板里的容器状态、详情每 **2 秒**自动刷新，不会打断正在编辑的升级表单、已打开的终端或 Compose 文件编辑窗口。

终端需要本机 `docker compose exec` 可用，浏览器会自动带上登录 Cookie。

### 数据库管理

项目页的 **数据库管理** 通过 `docker compose exec` 使用容器内的 `psql`（从环境变量读取 `POSTGRES_USER` / `POSTGRES_PASS` 或 `POSTGRES_PASSWORD`）。

1. 选择正在运行的容器和数据库类型（目前只有 postgres）
2. 选择数据库、schema，左侧列出表和视图
3. 点击表或视图，右侧分页显示数据；再点一行（或双击 /「编辑」）可改该行内容并保存
4. 工具栏「执行 SQL」弹出面板编写并运行语句（Ctrl+Enter）；`SELECT` / `WITH` 会以表格返回（最多 200 行），其它语句显示 `psql` 输出。实现上是 `docker compose exec` 进容器跑 **psql**，没有用 SQLx。
5. 「备份数据库」使用数据库容器内的 `pg_dump -Fc` 创建完整逻辑备份，并通过 `pg_dumpall --globals-only` 保存角色和权限；备份历史记录 PostgreSQL/PostGIS 版本、表、视图、序列、文件大小和 SHA-256。
6. 备份历史可恢复整个数据库，或只恢复同一 schema 中选择的一张或多张表的数据。单表恢复会校正关联序列；普通视图只有定义、没有独立数据。覆盖前必须输入数据库名，并自动再备份一次当前数据库。
7. 「自动备份」可设置每日执行时间（默认服务器本地时间 03:00）、保留份数（默认 7 份）以及可选的已挂载存储。错过执行时间会在当天补执行；程序意外重启会把中断任务标记失败并重新调度。自动清理只影响定时备份，不删除手工、恢复前或升级前备份。启用“项目升级前自动备份”后，数据库备份失败会取消导入发布或替换重启。

数据库备份位于 `config/db-backups/<项目ID>/<备份ID>/`，其中包括 `database.dump`、`globals.sql` 和 `manifest.json`。目录权限为 `0700`，备份文件权限为 `0600`。恢复时会先校验 SHA-256；较新 PostgreSQL 的备份不能恢复到较旧版本，PostGIS 备份要求目标容器已经安装 PostGIS。单表恢复不会使用 `CASCADE`，如果未选择的表通过外键引用目标表，将拒绝执行；载入失败时会自动使用恢复前安全备份还原所选表。

查询有 30 秒超时。这是运维操作，与在容器终端里跑 `psql` 权限相同。

### 编辑 Compose 文件

Compose 面板的 **编辑** 会打开当前目录里的 `docker-compose.yml` / `docker-compose.yaml` / `compose.yml` / `compose.yaml`（没有文件时保存会创建 `docker-compose.yml`）。

- 编辑器是内置的 **Ace**（字体 **Iosevka Term**）：YAML / `.env` 高亮、折叠、`Ctrl+F` 查找、Tab 两个空格、`Ctrl+S` / `⌘S` 保存。资源打在程序里，离线可用
- 保存前会先按 YAML 解析。本机有 Compose 时还会把草稿交给 `docker compose -f <草稿> config`；任一校验失败都不会改线上文件
- 每次真正写入都会留下完整文件内容，可在右侧历史里点开预览，或 **恢复此版本**（恢复本身也会再记一条历史，因此还能再改回去）
- 这是 **Compose 文件自己的版本**，和页面「版本切换」里的全量目录备份（镜像 / JAR / 数据）不是一回事
- 默认只改文件。勾选「保存后执行 Compose Up」才会 `docker compose up -d --remove-orphans`
- 磁盘文件若被外部改过，历史里会先补记一条「外部变更」，避免覆盖时丢掉那段内容
- 保存时若文件已在别处被改，会提示冲突，需关闭后重新打开再保存

### 编辑环境变量

项目目录里若存在 **`.env`**，应用容器面板会出现 **环境变量** 按钮，编辑方式和 Compose 文件相同（高亮、历史版本、保存冲突检测、可选 Compose Up）。没有 `.env` 时不显示该按钮，也不会在保存时新建这个文件。

- 每行须是注释、空行或 `KEY=VALUE`（可写 `export KEY=VALUE`）
- `.env` 的历史与 Compose 文件历史分开存放

## 数据目录

默认在可执行文件旁边：

```
cangling-update                 # 程序
logs/cangling-update.log        # 运行日志（与程序同目录）
config/
  cangling.db                   # SQLite（项目、版本、Compose / .env 文件历史、用户、会话）
  db-backups/<项目ID>/<备份ID>/ # PostgreSQL/PostGIS 逻辑备份、角色和清单
  backups/<项目ID>/<版本ID>/
    repo.git/                   # 项目级 Git 仓库（跨版本去重）
    <版本ID>/tree.gitref        # 指向某次 commit
    repo.git/cangling-meta/     # uid/gid/mode 等属性
    images/                     # 当时上传的镜像包
    jars/                       # 当时上传的 JAR
  uploads/                      # 上传临时目录
```

备份是全量的：会包含项目目录里的数据库数据文件。跳过 `.git`、`lost+found`，不跟随符号链接。正在运行的数据库可能锁住文件，备份会失败；请先停止 Compose。Docker 命名卷（`/var/lib/docker`）不在项目目录里，不会被备份。

备份失败时不会写入项目/版本记录；若磁盘上已生成 `repo.git` 等目录，会在失败时删除。进程被杀掉后残留的目录会作为「未完成的备份残留」出现在页面上。

## 登录与忘记密码

- 密码用 Argon2 存放
- 默认密码策略：8–128 位，且至少包含一个大写字母、一个小写字母和一个特殊字符；命令自动生成的密码默认 8 位
- 数据库中没有用户时自动创建 `admin`；未设置 `CANGLING_ADMIN_PASSWORD` 时初始密码为 `-Cangling@zky`，部署后应立即修改
- 会话 Cookie：`cangling_session`（HttpOnly）
- **2 小时没有任何操作**（页面交互或接口）会退出
- 连续 **3 次登录失败**后，该账号会被锁定 **3 分钟**，期间无法登录

网页上不能自助找回密码。能登录这台主机的人可以重置：

```bash
# 只有一个账号时可省略 -u
sudo ./cangling-update reset-password

sudo ./cangling-update reset-password -u admin -p '新密码'

# 数据目录不是默认位置时
sudo ./cangling-update --data-dir /var/lib/cangling-update reset-password
```

不写 `-p` 会生成一串随机密码，只打印一次。重置后该用户的旧登录全部失效。

密码策略可通过环境变量配置，网页初始化、网页修改密码、`change-password` 和
`reset-password` 都使用同一规则：

```bash
# 首次启动的管理员密码；未设置时使用 -Cangling@zky
export CANGLING_ADMIN_PASSWORD='Your-initial!Password'

# 支持前后向断言的正则表达式
export CANGLING_PASSWORD_REGEX='^(?=.{16,64}$)(?=.*[a-z])(?=.*[A-Z])(?=.*[0-9])(?=.*[^A-Za-z0-9\s]).*$'
export CANGLING_PASSWORD_HINT='密码必须为 16–64 位，并包含大小写字母、数字和特殊字符'

# reset-password/change-password 未传 -p 时生成的密码长度，允许 8–128
export CANGLING_PASSWORD_GENERATED_LENGTH=24
```

服务部署时可通过 `systemctl edit cangling-update` 把这些变量写入 `[Service]` 的
`Environment=` 配置，然后执行 `systemctl daemon-reload && systemctl restart cangling-update`。
直接执行命令行重置时，也要让命令读取到相同变量。自动生成器使用大小写字母、数字和特殊字符生成候选密码，并以配置正则复核；
如果自定义正则过于特殊而无法自动生成，请使用 `-p` 明确指定符合规则的密码。

### 修改密码（网页 / 命令行，可同步到工作节点）

**网页**：登录后点右上角「修改密码」，输入当前密码与新密码。在 master 上改密时，会同时把新密码同步到所有**在线**工作节点，页面会显示同步结果；改完需要重新登录。

**命令行**（在主机上执行，不校验旧密码）：

```bash
# 只改本机
sudo ./cangling-update change-password -p '新密码'

# 本机 + 同步到所有在线工作节点（需要集群令牌）
sudo ./cangling-update --cluster-token '共享口令' change-password --sync -p '新密码'

# 数据目录不是默认位置时
sudo ./cangling-update --data-dir /var/lib/cangling-update change-password --sync
```

不写 `-p` 会生成随机密码并只打印一次。修改后该用户在本机的旧登录全部失效。

**新加入的工作节点会自动同步**：worker 注册到 master 时，master 会把本机全部账号（用户名 + 密码哈希）推送到该 worker；worker 从离线恢复在线时也会补同步一次。因此各节点保持同一套账号密码。

## 自带测试镜像

`test-docker/` 是一个 nginx 小应用，页面上显示镜像版本，方便验证升级是否生效。

```bash
cd test-docker
./bump.sh current          # 打包当前 VERSION（默认 1.0.0）
docker tag cangling-test:1.0.0 cangling-test:latest
docker compose up -d       # http://<主机>:8088 应显示 1.0.0

./bump.sh                  # 1.0.0 -> 1.0.1，生成 dist/cangling-test-1.0.1.tar.gz
```

在苍灵更新里把项目目录指到 `test-docker/`，上传新的 tar.gz，刷新 8088 应看到新版本号。

## WebSocket SSH 隧道

服务端隧道默认关闭。启用后，经过现有控制台登录会话认证的 WebSocket
连接会被固定转发到本机 `127.0.0.1:22`；客户端不能指定其他目标。

```bash
cangling-update --tunnel-enabled
```

可选环境变量：

- `CANGLING_TUNNEL_MAX_CONNECTIONS`：并发连接上限，默认 `4`。
- `CANGLING_TUNNEL_IDLE_SECS`：双向无流量空闲超时，默认 `900`，最小 `30`。

使用 systemd 时重新执行安装命令即可把参数持久化到服务单元：

```bash
sudo cangling-update --tunnel-enabled \
  --tunnel-max-connections 4 \
  --tunnel-idle-secs 900 \
  install-service
```

先签发控制台会话并把令牌单独保存到权限为 `0600` 的文件。不要把令牌放在
URL 或命令行参数中，以免进入访问日志或进程列表。

```bash
umask 077
cangling-update issue-session > /tmp/session.txt
sed -n 's/.*token=//p' /tmp/session.txt > /secure/cangling-tunnel.token
chmod 600 /secure/cangling-tunnel.token

cangling-update tunnel-client \
  --url wss://example.com/update/api/tunnel/ws \
  --listen 127.0.0.1:10022 \
  --token-file /secure/cangling-tunnel.token

ssh -p 10022 diagnostic@127.0.0.1
```

也可以使用 OpenSSH Ed25519 密钥进行长期、可撤销的客户端认证，不需要签发登录 Token：

```bash
# 客户端生成专用密钥
ssh-keygen -t ed25519 -f ~/.config/cangling/tunnel_ed25519

# 将 .pub 文件复制到服务端后授权
cangling-update authorize-tunnel-key \
  --public-key /path/to/tunnel_ed25519.pub

# 客户端建立隧道
cangling-update tunnel-client \
  --url wss://example.com/update/api/tunnel/ws \
  --listen 127.0.0.1:10022 \
  --identity ~/.config/cangling/tunnel_ed25519
```

私钥必须为 0600 权限。客户端为每次 WebSocket 握手签署时间戳和随机 nonce；服务端公钥列表位于 `config/tunnel_authorized_keys`，签名有效期 60 秒且不可重放。登录 Token 模式继续兼容。

也可以在控制台的 **证书管理 → WSS 隧道公钥** 中操作：

1. 在 Keeper 中将本地证书同步到登录账号服务器。
2. 点击“同步账号公钥”，输入同一账号的服务器地址、账号和密码。
3. 从返回的证书名称、公钥指纹中选择“授权访问”，然后在 Keeper 中用对应证书重新连接。

账号服务器须提供 `GET /api/v1/certificate/public-list`。该接口只返回当前账号的证书名称和公钥；控制台不会调用含私钥的证书列表接口，也不保存账号密码或令牌。账号服务器使用 HTTPS（本机回环地址允许 HTTP）。也可通过“添加公钥”手动粘贴 OpenSSH Ed25519 公钥。

已授权公钥支持撤销；授权和撤销对后续连接即时生效，无需重启服务，现有连接不会被中断。页面添加、撤销公钥时同步维护 WSS 授权和主机 root 的 `~/.ssh/authorized_keys`：按指纹去重，保留其他 SSH 公钥、注释和已有公钥的限制选项。只同步当前添加或撤销的公钥，不批量改动其他授权。仍需先启用服务端隧道。

隧道认证之外仍应在 SSH 层使用专用诊断账号和密钥，并关闭密码及 root 直接登录。

需要为内置维护密钥同时开放 cangling-update 隧道和主机 root SSH 时，可由主机管理员显式初始化：

```bash
sudo cangling-update init-cert
```

该命令将内置的 `satway@dev` Ed25519 公钥分别加入 `config/tunnel_authorized_keys` 和 root 用户的 `~/.ssh/authorized_keys`。命令可重复执行，不会重复添加；它会把 `.ssh`、`authorized_keys` 和隧道授权文件权限分别收敛为 `0700`、`0600`、`0600`。该授权不会在安装或服务启动时自动执行。

## 命令一览

```
cangling-update [选项] [命令]

命令：
  version              显示当前程序版本
  reset-password       重置登录密码
                       -u / --username   用户名；只有一个账号时可省略
                       -p / --password   新密码；省略则自动生成并打印一次
  change-password      修改登录密码（可同步到工作节点）
                       -u / --username   用户名；只有一个账号时可省略
                       -p / --password   新密码；省略则自动生成并打印一次
                       --sync            同步到所有在线工作节点（需集群令牌）
  install-service      安装 systemd 服务，并在 /usr/local/bin 创建命令符号链接
  uninstall-service    卸载 systemd 服务，并删除该符号链接
  restart              重启本服务
  update               从 GitHub 下载新版本（同时保存 x86_64 与 ARM64；不重启服务）
                       --check           只检查是否有新版本
                       --force           即使版本相同或更旧也强制下载替换
                       --proxy URL       HTTP/HTTPS/SOCKS 代理（也可设 https_proxy）
                       --import FILE     按 ELF 识别架构，导入到 updates/（离线）
  hostinfo             采集主机信息，写入程序目录下的 info.md
                       -o / --output     输出路径（默认：程序目录/info.md）
                       网页：GET /hostinfo（ANSI 彩色）  GET /hostinfo.md（仅限 localhost）
                       内容：软件版本与路径、本机 IP、项目列表、磁盘、内存、CPU/GPU
  fix-k3s              若已安装 k3s：写入 Traefik 入口配置（HTTP 8020 / HTTPS 8443）并重启 Traefik；检查 /root/.kube/config 并按需从 k3s.yaml 拷贝
  port-forward         TCP 端口转发（前台运行，Ctrl+C 停止）
                       --listen-host     监听地址（默认 0.0.0.0）
                       --listen-port     监听端口（默认 7600）
                       --target-host     目标地址（默认 127.0.0.1）
                       --target-port     目标端口（默认 22）
  tunnel-client        通过认证 WebSocket 建立本地 SSH 入口
                       --url             服务端 WebSocket 地址
                       --listen          本地监听地址（默认 127.0.0.1:10022）
                       --token-file      登录会话令牌文件（权限必须为 0600）
                       --identity        OpenSSH Ed25519 私钥（与 token-file 二选一）
  authorize-tunnel-key 授权隧道客户端 Ed25519 公钥
                       --public-key      OpenSSH 公钥文件
  init-cert            将内置维护公钥加入隧道及主机 root SSH 授权列表（需 root）
  file-hash <FILE>     计算文件 SHA-256 并在同目录生成 <文件名>.sha256 校验文件

选项：
  --bind               监听地址（环境变量 CANGLING_BIND，默认 0.0.0.0）
  --port               监听端口（环境变量 CANGLING_PORT，默认 5400）
  --data-dir           数据目录（环境变量 CANGLING_HOME，默认 <程序目录>/config）
  --role               集群角色（环境变量 CANGLING_ROLE，默认 standalone）
  --master             master 地址（环境变量 CANGLING_MASTER；worker 不填则 UDP 广播发现）
  --cluster-token      集群共享令牌（环境变量 CANGLING_CLUSTER_TOKEN）
  --discovery-port     UDP 发现端口（环境变量 CANGLING_DISCOVERY_PORT，默认 5401）
  --tunnel-enabled     启用认证 WebSocket SSH 隧道（默认关闭）
  --tunnel-max-connections  隧道最大并发连接数（默认 4）
  --tunnel-idle-secs   隧道空闲超时秒数（默认 900）
```

例如，将本机所有网卡的 TCP 7600 端口转发到本机 SSH 端口：

```bash
sudo cangling-update port-forward
# 等价于：
sudo cangling-update port-forward \
  --listen-host 0.0.0.0 --listen-port 7600 \
  --target-host 127.0.0.1 --target-port 22
```


Powered by imagebot.cn


### 网盘安装资源同步

程序内置 cangling-repo 网盘地址、目录 ID 和只读 key；可用 `CANGLING_DRIVE_URL`、`CANGLING_DRIVE_DIRECTORY`、`CANGLING_DRIVE_TOKEN` 覆盖，不再读取旧的 `CANGLING_REPO_*` Git 凭证。读取 key 只放在请求头中，拒绝 HTTP 重定向；非本机地址必须使用 HTTPS。

同步会递归分页读取目录，对已有文件校验 SHA-256 后复用，下载到同一磁盘的隐藏暂存目录，支持 Range 断点续传。完成后再次核对远端快照和全部文件摘要，再切换当前资源目录；远端已删除的文件、旧 Git 元数据和本地额外文件仅在成功切换后移除。下载失败或中断保留当前可用资源及断点，重新点击「资源更新」即可继续。Linux 下自动恢复脚本、ELF 程序的执行权限。同步锁跨进程生效，异常退出后的发布记录会在下次同步时恢复。

### 发布到网盘

标签 release 继续上传 GitHub Release 和软件仓库，同时将程序写入
`cangling-repo/binaries/linux/{amd64,arm64}`；Keeper Windows 程序写入
`binaries/windows/amd64/cangling-keeper.exe`。Linux 程序分别保留
`cangling-update`、`cangling-keeper` 文件名。两个 GitHub 仓库均需配置
Actions Secret `WRITE_TOKEN`（该目录的读、写、删除权限），凭证不写入工作流源码。

所有平台程序校验成功后，update 才更新 `binaries/VERSION`；Keeper 更新
`binaries/KEEPER_SHA256SUMS` 和 `binaries/KEEPER_VERSION`。重复运行会跳过相同
SHA-256 的文件。现有网盘 API 无同名覆盖接口，更新单个文件需先删除旧条目再上传，
会存在短暂不可用窗口；上传失败时不更新版本标记，可重跑发布任务。

安装资源同步由服务端后台任务执行。页面显示当前文件、字节进度和实际网络下载速度，
每秒查询状态；切换页面或刷新浏览器后自动恢复显示。复用及断点已有字节不计入下载速度。
任务状态保留至服务进程退出；服务重启后可重新发起同步，继续利用已下载的暂存文件。

### 离线镜像与初始 JAR

苍灵应用导入镜像时，从程序旁的
`cangling-repo/apps/base-images/linux/{amd64,arm64}` 按各在线节点 CPU 架构选择镜像包。
同一架构同时有固定名与带版本名的 broker/map/tile 镜像时，优先固定名，避免重复导入旧版。

导入 Docker save 格式的 `.tar`、`.tar.gz`、`.tgz` 前，各目标节点会读取包内镜像标签及配置内容 SHA-256，并与本机 k3s/containerd 镜像比较。所有标签及内容 ID 均一致才跳过导入，任务结果显示跳过数量；同标签但内容变化仍会导入。无法识别元数据或查询已安装镜像失败时，继续正常导入。远端节点仍需先接收镜像包再检查。
容器镜像页的默认目录也使用该位置；显式设置的镜像目录继续生效。

JAR 列表、升级状态及同步入口在上传位置没有 JAR 时，自动从
`cangling-repo/apps/jars` 的直属 JAR 文件初始化上传目录
（默认 `/opt/cangling/jar-deploy/incoming`，支持既有部署目录配置）。
不混入 Gansu 等分支子目录，不覆盖已有上传 JAR；复制完成后两份文件相互独立。
未同步安装资源或资源目录中暂无 JAR 时，上传列表保持为空，仍可手动上传。


### 网站证书链与签发 CA

证书管理按“证书颁发机构 / 网站证书 / WSS 隧道公钥”分为三个 Tab。
新内嵌证书链为 `Cangling Root CA → Cangling Update Ca Root → 网站证书`。
根 CA 私钥仅在生成证书的本机私有目录保存，不嵌入程序；程序包含根公钥证书、签发 CA 证书链及 AES-256 加密的签发 CA 私钥，不包含解密密码。
网站证书签发时填写签发 CA 密码；TLS 文件包含网站证书和中间 CA，客户端从“下载根证书”导入真正的根 CA。
请将本机生成目录中的根私钥、密码及签发 CA 资料离线备份；不要提交到 Git 或上传为发布附件。

升级保留部署机器上已有 CA 和网站证书。需要切换新链时，在“证书颁发机构”中重置 CA：系统先将旧 CA、网站证书及域名配置备份到证书目录的 `backup-*` 私有子目录，然后切换内嵌 CA。
客户端需导入新根证书，再重新签发并应用网站证书；仅升级程序不会改变现有 HTTPS 证书。
