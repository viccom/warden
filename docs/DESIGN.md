# warden 设计文档

> 本文档记录 warden 的架构、数据模型、API 与关键决策,是开发的权威参考。
> 进度与分 Phase 路线图见 [`ROADMAP.md`](./ROADMAP.md);反向代理(Phase 6)的设计决策 D1-D13 见 [`PLAN-REVERSE-PROXY.md`](./PLAN-REVERSE-PROXY.md)。后续会话先读 ROADMAP 进度,再回本文档查设计。

## 1. 项目定位

`warden` 是一个 **Rust 进程监护管理工具**(supervisord / pm2 风格的 supervisor daemon),用于在边缘端统一拉起、监护、监测一组本地进程;并内置**基于域名的 L7 反向代理**(Phase 6,`reverse-proxy` feature 默认开启)把被监护的 Web 服务按子域对外暴露——典型部署为 nginx/OpenResty/caddy 等前置代理终止 TLS,warden 以纯 http 入口做二级分流(见 §2.1)。

- **形态**:一个 daemon 进程,内含监护引擎 + HTTP API server。所有能力通过本地 HTTP API 暴露,**API 契约先行**;TUI(Phase 3)与 Web 前端(Phase 4)都连同一 API。
- **管理模型**:自带监护 —— daemon 自己 `spawn` 子进程、接管 stdout/stderr、监听退出、按策略决定是否重启。不依赖被管理程序是"服务型程序"(区别于 serviceMgr-tui 的 OS 原生服务注册模式)。
- **daemon 自身存活**:Phase 2 通过自注册成 Windows Service / systemd 服务实现开机自启与后台常驻(此时反向复用 OS 服务注册能力注册它自己)。Phase 1 daemon 仅前台运行(`warden run`)。
- **平台**:Windows 优先(LTSC 2021 现场),代码用 `cfg(target_os)` 抽象,Linux/macOS 可编译。
- **归属**:独立通用工具。`config/services.example.toml` 预置 rs-iot 三件套作为典型用例。

## 2. 架构形态

```
┌─────────────────── warden daemon ───────────────────┐
│                                                      │
│  ┌──────────────┐         ┌────────────────────┐     │
│  │  Supervisor  │  共享   │   HTTP API (axum)  │     │
│  │  监护引擎    │←───────→│   :8789 (本地)     │     │
│  │              │  状态   │                    │     │
│  │ • 状态机     │         │  services CRUD     │     │
│  │ • spawn/wait │         │  start/stop/restart│     │
│  │ • restart/   │         │  logs (SSE 流)     │     │
│  │   backoff    │         │  metrics           │     │
│  │ • LogHub     │         │  health            │     │
│  │ • metrics    │         └─────────┬──────────┘     │
│  └──────┬───────┘                   │                │
│         │ tokio::process::Command::spawn             │
│    ┌────┴────────┬───────────┬───────────┐           │
│    ▼             ▼           ▼           ▼           │
│  子进程A      子进程B      子进程C    (任意进程)      │
│  (rs-iot)   (reasonix)   (gateway)                   │
│                                                      │
│  config.toml 加载 + 热重载   tracing 多 layer        │
│  graceful shutdown (CancellationToken)               │
└──────────────────────────────────────────────────────┘
              ↑ HTTP 127.0.0.1:8789 (静态 token)
        curl / 外部程序
        TUI (Phase 3) / Web (Phase 4) 后续接入
```

**数据流**:`config.toml` → `Vec<ServiceConfig>` → Supervisor 为每个服务建 `ProcHandle`(LogHub + `Mutex<ProcInner>` 运行态)→ 用户/外部经 HTTP 触发 start/stop/restart → Supervisor 操作子进程、状态机流转 → API 查询返回实时状态/日志/指标。

### 2.1 反向代理(`src/proxy/`,Phase 6)

反代引擎与监护引擎并列,共享 Supervisor 快照(查 `proxy=true` 服务):

```
前置代理(nginx/OpenResty/caddy,终止 TLS)          warden 直接暴露(可选)
        │ http(透传 Host)                                │
        ▼                                                ▼
┌─ [proxy] 入口 ─────────────────────────────────────────────────┐
│ http_bind ───────┐  配 https_bind 时:http 入口全量 301 → https   │
│ https_bind(rustls│ TLS 终止:单张通配证书(D10),mtime 30s 热重载  │
│ TLS 终止)────────┘  证书到期 1h 检测告警 + 可选 renew_command     │
│                                                                  │
│ HostRouter 按 Host 匹配(确定性顺序):                              │
│   精确 host > 通配单层(*.<domain> 最长后缀) > auto(proxy=true 服务) │
│   未命中 → 421;服务停止 → 503;缺 ui_url → 502                     │
│                                                                  │
│ forward:hyper-util legacy client 流式直传(body 零重组)            │
│   WS 隧道(copy_bidirectional)· X-Forwarded-* 追加(XFP 链式透传)   │
│   错误页 HTML 转义防 XSS · 按路由聚合 metrics · access log 按日轮转 │
└──────────────────────────────────────────────────────────────────┘
        │ to: http(s)://upstream(https 上游经 hyper-rustls,可配私有 CA)
        ▼
   被监护的 Web 服务(argus / safe-bot / …)
```

- **热生效**:`SharedProxyConfig = Arc<RwLock<Arc<ProxyConfig>>>`——路由 CRUD API / config reload 写 shared 即时生效(免重启);监听口/证书变更仍需重启。metrics 键 = 命中的路由模式(通配按配置 host 聚合,键基数有界)。
- **证书外部托管(D13)**:warden 不内置 ACME——签发/续期由 acme.sh/lego 等外部程序承担,warden 职责 = 消费 `cert_file/key_file`(mtime 热重载)+ 到期检测告警 + 可选 `renew_command` 触发(unix sh -c / windows cmd /C,600s 超时强杀,24h 成功冷却)。协同流程见 [`TESTING-ACME.md`](./TESTING-ACME.md)。
- **feature 门控**:`reverse-proxy` 默认开启;`--no-default-features`(desktop 形态)整体不编译。

## 3. 技术栈

与 rs-iot 同版本栈,便于统一维护与代码风格延续。

| 用途 | crate | 版本 |
|---|---|---|
| async runtime | tokio | 1 (full) |
| HTTP server | axum | 0.8 (macros) |
| middleware | tower / tower-http | 0.5 / 0.6 (trace, cors) |
| 序列化 | serde / serde_json / toml | 1 / 1 / 0.8 |
| 日志 | tracing / tracing-subscriber / tracing-appender | 0.1 / 0.3 (env-filter) / 0.2 |
| 错误 | thiserror (库) + anyhow (bin) | 2 / 1 |
| CLI | clap | 4 (derive) |
| 流式 | tokio-stream / futures-util / bytes | 0.1 / 0.3 / 1 |
| 并发表 | dashmap | 6 |
| 资源采集 | Linux 直读 /proc(非 Linux 用 sysinfo) | sysinfo 0.32 |
| 时间 | chrono | 0.4 (serde) |
| 其他 | async-trait / directories | 0.1 / 5 |
| 配置文档级编辑 | toml_edit | 0.20(CRUD 写回,保注释) |
| 端口采集 | netstat2 | 0.11 |
| 输出编码 | encoding_rs | 0.8(GBK/CP936) |
| OS 服务 | windows-service / windows-sys | 0.7 / 0.59(Windows target) |
| TUI | ratatui / crossterm | 0.30 / 0.28 |
| API 客户端 | reqwest / reqwest-eventsource | 0.12 / 0.6 |
| 取消信号 | tokio-util | 0.7(rt,CancellationToken) |
| 反代 HTTP 客户端 | hyper / hyper-util / http-body-util | 1 / 0.1 / 0.1(legacy client 流式直传) |
| 反代 TLS | rustls / tokio-rustls / hyper-rustls | 0.23 / 0.26 / 0.27(均 ring 后端,避开 aws-lc-rs 编译依赖) |
| 证书解析/锚 | x509-parser / webpki-roots | 0.18 / 0.26(到期检测 / 上游 TLS 根) |
| 日志去噪 | strip-ansi-escapes | 0.2 |
| 测试 dev-dep | rcgen / time / tokio-tungstenite / sha2 | 0.14 / 0.3 / 0.29 / 0.10(现场签证书 / WS 客户端 / 完整性校验) |

edition 2021 / rust-version 1.81。Web UI 用 `include_str!` 零依赖嵌入(未引入 rust-embed);桌面版(Tauri 2)为 workspace 成员,以 `default-features = false` 依赖根 crate(无反代形态,决策 D6),见 `desktop/`。

## 4. 目录结构

```
warden/                          workspace:根 crate warden + desktop/(桌面版)
├── Cargo.toml                   workspace + 根 crate(lib + bin)+ 测试 helper bins
├── rust-toolchain.toml          stable + rustfmt + clippy
├── .gitignore
├── docs/                        DESIGN/ROADMAP/PLAN-*/RESEARCH-*/TESTING-*
├── config/services.example.toml rs-iot 三件套预置示例(+ crash/test 演示配置)
├── web/index.html               内置 Web UI 单页(routes_ui 经 include_str! 嵌入)
├── src/
│   ├── main.rs                  clap CLI(run/tui/install/uninstall/service)
│   ├── lib.rs                   库入口;run_app / serve_with_shutdown 编排
│   ├── config.rs                toml 配置 + Default + 路径查找 + cwd 锚定 + 校验
│   ├── config_edit.rs           配置文件文档级编辑(toml_edit;CRUD 写回唯一数据源)
│   ├── error.rs                 thiserror WardenError + impl IntoResponse
│   ├── model.rs                 ServiceConfig/ProcState/RestartPolicy/HealthCheck/ProcMetrics
│   ├── logs.rs                  LogHub(VecDeque 环缓冲 + broadcast + 文件轮转)
│   ├── service/                 OS 自注册(windows.rs:SCM+UAC;systemd.rs:框架已写未实测)
│   ├── supervisor/
│   │   ├── mod.rs               Supervisor 引擎(DashMap<name, Arc<ProcHandle>>)
│   │   ├── proc.rs              单进程 spawn/wait/restart/backoff 状态机
│   │   ├── metrics.rs           ProcSampler 周期采样(Linux 直读 /proc;含端口子树索引)
│   │   ├── procfs.rs            Linux /proc 最小读取层(stat/statm/ppid 索引;仅 linux)
│   │   ├── health.rs            TCP 健康检查 + webhook 告警
│   │   ├── ports.rs             监听端口发现(netstat2 采集 + PID 子树过滤)
│   │   └── signal.rs            优雅停止信号 + Job Object 进程树 + 隐藏 console
│   ├── proxy/                   反向代理(reverse-proxy feature 门控)
│   │   ├── mod.rs               引擎装配(http/https 入口 + SharedProxyConfig 热生效 + 路由级 metrics + drain)
│   │   ├── router.rs            HostRouter(精确 > 通配单层 > auto;Decision 携带命中 pattern)
│   │   ├── forward.rs           流式直传/WS 隧道/X-Forwarded-*/301 重定向/错误页(XSS 转义)
│   │   └── tls.rs               rustls acceptor + 证书 mtime 30s 热重载 + 1h 到期检测 + renew_command
│   ├── tui/                     ratatui 终端客户端(api/mod/ui)
│   └── api/
│       ├── mod.rs               build_router + AppState + token 中间件 + Tauri CORS
│       ├── auth.rs              静态 token 鉴权(Header Bearer)
│       ├── routes_service.rs    services CRUD + start/stop/restart + 组级启停
│       ├── routes_logs.rs       logs 快照 + SSE 流
│       ├── routes_health.rs     daemon 健康(版本/计数/title)
│       ├── routes_proxy.rs      反代状态 + 路由 CRUD(写回配置 + 热生效;feature 门控)
│       └── routes_ui.rs         内置 Web UI 单页
├── tests/                       集成测试(api_flow/supervisor_e2e/graceful_stop_e2e/
│                                group_priority_e2e/ports_e2e/crud_config_e2e/
│                                shutdown_e2e/shutdown_console_e2e/tui_api_e2e/read_example/
│                                parent_death_e2e/sigterm_e2e/lifecycle/
│                                proxy_e2e/proxy_admin_e2e/proxy_tls_e2e/
│                                proxy_accesslog_e2e/proxy_warn_e2e)
│   └── helpers/                 测试辅助 bin(graceful/gbk/stamp/port_listener target)
└── desktop/                     Tauri 2 桌面版(src-tauri Rust + src Vue3,见 PLAN-DESKTOP.md)
```

## 5. 核心数据模型(`model.rs`)

### 5.1 配置层(从 toml 反序列化,持久于配置文件)

```rust
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct ServiceConfig {
    pub name: String,                            // 唯一标识
    #[serde(default)] pub display_name: String,
    #[serde(default)] pub description: String,
    pub command: String,                         // 可执行文件路径
    #[serde(default)] pub args: Vec<String>,     // 参数数组(优于 serviceMgr-tui 单字符串)
    #[serde(default)] pub working_dir: Option<String>,
    #[serde(default)] pub environment: HashMap<String, String>,
    #[serde(default)] pub auto_start: bool,      // daemon 启动时拉起
    #[serde(default)] pub auto_restart: bool,    // 崩溃自动重启,默认 false
    #[serde(default)] pub restart: RestartPolicy,
    #[serde(default)] pub health: Option<HealthCheck>,
    #[serde(default)] pub ui_url: Option<String>,        // 管理入口,UI「打开」按钮
    #[serde(default)] pub config_file: Option<String>,   // 子进程配置文件,UI「编辑」入口
    #[serde(default = "default_graceful_timeout_secs")] pub graceful_timeout_secs: u64, // 默认 10
    #[serde(default)] pub output_encoding: Option<String>, // "gbk"/"cp936"/"utf-8";None=UTF-8
    #[serde(default)] pub group: Option<String>,   // 分组标签(纯展示,不参与排序)
    #[serde(default)] pub priority: u32,           // 启动优先级:小者先启动、越后停止;同值按 name 字典序
    #[serde(default)] pub proxy: bool,             // 经反代域名暴露(auto 路由;需 ui_url)
    #[serde(default)] pub subdomain: Option<String>, // auto 子域标签,缺省 = name 小写([a-z0-9]+)
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct RestartPolicy {
    #[serde(default)] pub mode: RestartMode,          // 默认 Always
    #[serde(default = "default_expected_exit_codes")] pub expected_exit_codes: Vec<i32>, // 默认 [0]
    pub max_retries: u32,            // 默认 3
    pub backoff_initial_ms: u64,     // 默认 1000
    pub backoff_max_ms: u64,         // 默认 60000
    pub backoff_factor: f64,         // 默认 2.0
    pub restart_window_secs: u64,    // 默认 60:窗口内重启超 max_retries 才算 Failed
}
// mode: Always(任意退出都重启,默认)/ Unexpected(退出码在 expected_exit_codes 内 →
//   Stopped 不重启,子进程自升级场景;被信号杀死记 -1 哨兵,需覆盖配 -1)/
//   Never(任意退出不重启);auto_restart=false 时一律按 Never 生效。
// expected_exit_codes 留空 = 任何退出码都不命中白名单,退化为退避重启,不建议。
// impl Default 给上述默认值

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum HealthCheck {
    Tcp { host: String, port: u16, timeout_ms: u64, interval_secs: u64 },
    // timeout_ms 默认 2000,interval_secs 默认 5
}
```

### 5.3 反代配置(`config.rs`,`[proxy]` 段;无条件解析,feature off 时 warn 忽略)

```rust
pub struct ProxyConfig {
    pub domain: Option<String>,                  // 根域(D10 单根域模型)
    pub http_bind: Option<String>,               // http 入口(配了 https 时全量 301 → https)
    pub https_bind: Option<String>,              // https 入口(TLS 终止)
    #[serde(default = "...")] pub connect_timeout_ms: u64,  // 默认 5000
    #[serde(default)] pub preserve_host: bool,   // 透传原始 Host 到上游
    #[serde(default, rename = "route")] pub routes: Vec<ProxyRoute>,
    pub cert_file: Option<String>,               // 通配证书(单张,D10)
    pub key_file: Option<String>,
    pub upstream_ca_file: Option<String>,        // https 上游私有 CA(缺省 webpki-roots)
    #[serde(default)] pub acme: AcmeConfig,
}

pub struct AcmeConfig {
    #[serde(default = "...")] pub expire_warn_days: u32,  // 默认 21
    pub renew_command: Option<String>,           // 到期告警时触发(unix sh -c / win cmd /C,
                                                 //   600s 超时强杀,仅成功计 24h 冷却)
}

pub struct ProxyRoute {
    pub host: String,                            // 精确 or *.<domain> 单层通配
    pub to: Option<String>,                      // 上游 URL(与 service 二选一)
    pub service: Option<String>,                 // 引用托管服务(取其 ui_url;停止 503/缺 ui_url 502)
    pub preserve_host: Option<bool>,             // 缺省 = 继承段级
}
```

### 5.2 运行态(内存,不持久化)

```rust
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "lowercase", tag = "state")]
pub enum ProcState {
    Stopped,
    Starting,
    Running { pid: u32, started_at: DateTime<Utc> },
    Stopping,
    Failed { reason: String, exit_code: Option<i32>, at: DateTime<Utc> },
    Restarting { attempt: u32, next_at: DateTime<Utc> },
}

```rust
pub struct ProcHandle {
    pub log: Arc<LogHub>,               // 该服务的日志收集器(锁外共享)
    pub(crate) inner: Mutex<ProcInner>, // 单锁保护全部运行态(config 同锁,更新原子)
}

pub(crate) struct ProcInner {
    pub config: ServiceConfig,               // 当前配置(update 运行中可替换,下次启动生效)
    pub state: ProcState,
    pub restart_count: u32,
    pub last_started_at: Option<DateTime<Utc>>,
    pub metrics: ProcMetrics,
    pub health: HealthStatus,                // health task 周期填充
    pub last_exit: Option<LastExit>,         // 最近一次自然退出(主动 stop 不记)
    pub ports: Vec<ListeningSocket>,         // 监听端口快照(metrics task 刷新,含孙进程)
    pub cancel: Option<CancellationToken>,
    pub task: Option<JoinHandle<()>>,        // 监护 task(子进程句柄归其独占,避免锁内 await)
    pub job: Option<JobTree>,                // 进程树追踪(Windows Job Object / Unix 进程组)
}

pub struct ProcMetrics {
    pub cpu_percent: f32,
    pub memory_kb: u64,
    pub sampled_at: Option<DateTime<Utc>>,
}
```

## 6. 监护状态机(`supervisor/`)

每个被监护服务在 Supervisor 里对应一个或一组后台 task。

```
                start()
   Stopped ──────────────► Starting ──spawn ok──► Running {pid, started_at}
     ▲                        │                        │
     │                  spawn fail                     │ child exit
     │                        ▼                        ▼
     │                      Failed    ┌──── auto_restart=false ────► Failed (exit!=0)
     │                                │
     │                                │   ┌── mode=unexpected 且 exit ∈ expected_exit_codes ──► Stopped(预期退出,不重启)
     │                                │   │
     │                                │   ┌── attempt < max ──► Restarting {attempt,next_at}
     │                                └───┤                    │ sleep(backoff)
     │                                    │                    ▼
     │                                    │                 Starting
     │                                    │
     │                                    └── attempt >= max(窗口内) ──► Failed
     │
     │  stop()
     └──── Stopping ◄───────────────────────── Running
                       kill ok
```

**关键行为**:
- **spawn**:`tokio::process::Command::new(command).args(args).envs(env).current_dir(working_dir).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()`。
- **spawn 失败零重试**:命令不存在/无权限等 spawn 即错 → 直接 `Failed{reason: "spawn 失败:…"}`,不进 backoff 重启决策(区别于进程退出路径;不采用 supervisord 的 FATAL 重试——坏路径重试无意义且徒刷日志)。
- **退出处理**:wait task `child.wait().await` → 据 `exit_code` + 生效模式决策(`auto_restart=false` 强制按 `Never`,否则用 `restart.mode`)。`restart_window`:距上次启动超过窗口则重置计数(避免长期运行的服务偶尔崩溃也被计入熔断)。被信号杀死 `exit_code=None`,白名单匹配记 `-1` 哨兵。
- **backoff**:第 n 次重试等待 `min(initial * factor^(n-1), max)`。例:1000ms → 2000 → 4000 → 8000 … 封顶 60000ms。
- **stop(优雅,2026-08-14 起)**:发信号(Linux SIGTERM / Windows `CTRL_BREAK_EVENT`,独立进程组精确投递;CTRL_C 不跨 group 是 Windows quirk)→ 等待 `graceful_timeout_secs` → 超时 `TerminateJobObject` 强杀整棵进程树。每个子进程一个 Job Object(`KILL_ON_JOB_CLOSE`):warden 崩溃/退出时子进程树全死,无孤儿。无 console 宿主(Service 会话 0 / 桌面版 GUI)经 `ensure_hidden_console` 保证 CTRL_BREAK 可投递。
- **日志接管**:spawn 后起两个 reader task,按行读 stdout/stderr → 推入该服务 `LogHub`(区分 stdout/stderr 标记)。
- **metrics**(2026-10 重构):每 2s 经 `ProcSampler` 按已知服务 PID 采 CPU/内存写入 `ProcInner.metrics`——Linux 直读 `/proc/<pid>/stat`/`statm`(差分算 CPU%,starttime 防 PID 复用),非 Linux sysinfo 定向刷新。端口子树索引每轮由 `/proc` 直扫 ppid 重建(用完即弃)。**弃用 sysinfo 全表刷新的根因**:其在 Linux 滞留全部 `/proc/<pid>/stat` 句柄且死进程条目永不移除,生产实测 15 天泄漏 52 万 FD / 7.9 GB RSS、CPU 随条目数涨至 ~18%。
- **有序启停**:`start_all`/`start_auto` 按 priority 升序(name 字典序 tie-break)启动 + **就绪推进**(每服务等到离开 Starting、上限 15s 再启动下一个,Failed/Restarting 不阻塞后续);`stop_all` 逆序(被依赖方最后停)。见 `Supervisor::ordered_names`/`start_ordered`。
- **监听端口发现**(`supervisor/ports.rs`):metrics task 周期采集全系统 socket 表(netstat2,Windows GetExtendedTcp/UdpTable / Linux netlink)→ 按**服务 PID 子树**(含孙进程,启动器形态)过滤 TCP LISTEN / UDP 绑定 → 写入 `ProcInner.ports`,经 `ServiceStatus.listening_ports` 透出。UDP 仅"已绑定"语义(无 listen),不支持 UDP 健康检查。

**并发模型**:Supervisor 持 `DashMap<String, Arc<ProcHandle>>`。每个服务的运行态(`ProcInner`:config/state/metrics/…)由单把 `Mutex` 保护(与 config 同锁,运行中 update 原子);长操作(spawn/wait/backoff sleep)在独立 tokio task,不阻塞 API 线程。这与 rs-iot 的 InstanceManager(states/handles/configs 多 DashMap)模式一致。

## 7. 日志收集(`logs.rs` —— LogHub)

每个服务一个 `LogHub`,提供历史回看 + 实时订阅 + 文件落盘三路:

```rust
pub struct LogLine {
    pub stream: LogStream,         // Stdout | Stderr
    pub ts: DateTime<Utc>,
    pub text: String,
}

pub struct LogHub {
    history: Mutex<VecDeque<LogLine>>,   // 容量 2000,满弹头
    tx: broadcast::Sender<LogLine>,      // 实时订阅(容量 256,慢消费者丢历史)
    file: Mutex<Option<RollingWriter>>,  // data_dir/logs/<name>/<date>.log,按日轮转
}
```

- **历史快照**:`snapshot(tail_n)` 从 VecDeque 取最近 N 行(供 `GET /logs?tail=N`)。
- **实时流**:`subscribe()` 返回 broadcast Receiver(供 `GET /logs/stream` 的 SSE 推送)。
- **文件落盘**:每行同步 append 到 `data_dir/logs/<name>/<YYYY-MM-DD>.log`(tracing-appender daily 风格)。Phase 1 落盘可选(`log_dir` 非空才写)。
- **保留清理**:`[daemon] log_retention_days > 0` 时启动即清一轮、此后每 6 小时按文件名日期删除过期轮转日志(`src/retention.rs`);仅匹配上述服务日志与 `<log_dir>/{warden,proxy-access}.log.<日期>`,未带日期/命名不符/非严格 `YYYY-MM-DD` 的文件不动,最近 24h 修改过的跳过。服务日志文件名是本地日期、warden/proxy 滚动日志文件名是 UTC 日期(tracing-appender),两个截止日分别按本地/UTC 日历日计算。

## 8. HTTP API

路由前缀 `/api/v1`。handler 返 `Result<Json<T>, WardenError>`,由 `IntoResponse` 统一转错误响应。

**鉴权与角色**(`src/api/auth.rs`):`auth_token` = 全功能;可选 `operator_token` = 操作权限(只读 + 启停既有服务)。角色识别与放行判定都是纯函数,放行表显式列举、**默认拒绝**——新端点默认仅全功能 token 可用,须在 `operator_allowed` 登记并补单测矩阵,才对操作权限开放。操作权限越权返 `403`(`WardenError::Forbidden`),token 无效返 `401`(纯文本)。未配置 `operator_token` 时行为与只有 `auth_token` 时一致。方案与决策点见 [`PLAN-API-AUTHZ.md`](./PLAN-API-AUTHZ.md)。

| Method | Path | 说明 |
|---|---|---|
| GET | `/` | 内置 Web UI 单页(状态/日志/CRUD/配置编辑/反向代理管理/站点直达) |
| GET | `/api/v1/health` | daemon 健康(版本、服务数、running/failed 计数、`[daemon] title`) |
| GET | `/api/v1/services` | 列出全部(配置 + 状态 + metrics 摘要) |
| POST | `/api/v1/services` | 新增服务(校验后写回配置文件,重名/运行中 409) |
| GET | `/api/v1/services/{name}` | 单服务详情 |
| PUT | `/api/v1/services/{name}` | 修改服务(写回配置文件;运行中保存下次启动生效) |
| DELETE | `/api/v1/services/{name}` | 删除服务(运行中 409) |
| POST | `/api/v1/services/{name}/start` | 启动 |
| POST | `/api/v1/services/{name}/stop` | 停止(优雅:信号 → graceful_timeout → 强杀进程树) |
| POST | `/api/v1/services/{name}/restart` | 重启(stop → start) |
| GET | `/api/v1/services/{name}/logs?tail=500` | 日志快照 |
| GET | `/api/v1/services/{name}/logs/stream` | SSE 实时流 |
| GET | `/api/v1/services/{name}/metrics` | CPU/内存/PID/uptime/监听端口 |
| GET | `/api/v1/services/{name}/config` | 服务配置(编辑表单预填用) |
| GET/PUT | `/api/v1/services/{name}/config-file` | 子进程配置文件读写(toml/json 校验+格式化) |
| POST | `/api/v1/services/start-all` | 启动全部(按 priority 有序) |
| POST | `/api/v1/services/stop-all` | 停止全部(逆序优雅) |
| POST | `/api/v1/groups/{group}/start` | 组内全部启动(按 priority) |
| POST | `/api/v1/groups/{group}/stop` | 组内全部停止(逆序) |
| POST | `/api/v1/config/reload` | 重新加载配置文件(diff 应用,消失的服务优雅移除) |
| GET | `/api/v1/proxy` | 反代状态(enabled/domain/binds/routes/metrics;feature 门控) |
| POST | `/api/v1/proxy/routes` | 新增路由(写回配置 + shared 热生效;重复/非法 409/400) |
| PUT | `/api/v1/proxy/routes/{host}` | 修改路由(host 是键,不可改) |
| DELETE | `/api/v1/proxy/routes/{host}` | 删除路由(热移除) |

- **鉴权(Phase 1)**:静态 token。`config.daemon.auth_token` 非空时校验 `Authorization: Bearer <token>`;`/api/v1/health` 放白名单(便于探活)。监听 `127.0.0.1`。JWT + login 列为后续增强(尚未实施)。
- **graceful shutdown**:`tokio_util::sync::CancellationToken` 监听 ctrl_c → `cancel()` → 停所有子进程 + 关 API(对齐 rs-iot `lib.rs` 模式)。
- **SSE**:`axum::response::Sse` + `tokio_stream::wrappers::BroadcastStream`,把 LogHub 的 broadcast 转成 SSE 事件流(对齐 rs-iot `/api/v1/events`)。

## 9. 配置(`config.rs`)

```toml
[daemon]
api_bind      = "127.0.0.1:8789"
auth_token    = "warden-secret-change-me"   # 留空 "" 则不鉴权
# operator_token = "…"                       # 操作权限 token:只读 + 启停既有服务,不能增删改(缺省无)
data_dir      = "./data"
log_dir       = "./logs"
# log_retention_days = 14                      # 日志保留天数(0 = 不清理;启用时最小 2;改动需重启)
# allowed_command_paths = ["/usr/local/bin", "/opt/app/bin"]   # 命令路径白名单(空 = 不限制;仅约束 API 新增/更换命令;按平台填绝对路径)
# alert_webhook = "http://127.0.0.1:9000/hook"   # 健康检查状态迁移告警(POST JSON)
# env = { RUST_LOG = "info" }                     # 全局环境变量(service 同名覆盖)
# title = "my-warden"                             # 桌面版窗口/标题栏名称(CLI 忽略)

[[service]]
name         = "..."
command      = "..."
args         = ["..."]
working_dir  = "..."
auto_start   = true
auto_restart = false
# 重启策略缺省走 RestartPolicy::default(),也可显式写:
# restart = { max_retries = 3, backoff_initial_ms = 1000, backoff_max_ms = 60000, backoff_factor = 2.0, restart_window_secs = 60 }
# 子进程自升级场景(旧进程 fork 后 exit 0 不当作崩溃)——dotted-key 多行写法:
# restart.mode = "unexpected"
# restart.expected_exit_codes = [0]

# 反向代理(整段缺省 = 不启用;完整字段见 config/services.example.toml 与 §5.3):
# [proxy]
# domain    = "example.com"
# http_bind = "127.0.0.1:8080"
# # https_bind = "0.0.0.0:8443"                    # TLS 终止(单张通配证书,mtime 30s 热重载)
# # cert_file / key_file / upstream_ca_file = "..."
# [proxy.acme]                                     # 证书到期检测 + 可选外部续期(D13)
# expire_warn_days = 21
# renew_command = "acme.sh --renew -d example.com"
# [[proxy.route]]
# host = "app.example.com"                         # 精确 host 或 *.example.com 单层通配
# to   = "http://127.0.0.1:9000"                   # 或 service = "..."(引用托管服务)
```

- **路径查找优先级**(CLI;桌面版另有独立链,见 `desktop/src-tauri/src/daemon.rs`):
  1. `$WARDEN_CONFIG` 环境变量
  2. `<exe_dir>/config/services.toml`
  3. `./config/services.toml`
  4. 平台标准位置(用户级,`directories` ProjectDirs;Windows `%APPDATA%\warden\config\services.toml`,Linux `~/.config/warden/services.toml`)
- **cwd 锚定**(`config_base_dir`,CLI 与桌面版同规则):daemon 启动时把进程 cwd 固定到配置基准目录——文件在 `<base>/config/` 下取 `<base>`,否则取文件所在目录。配置内相对路径(working_dir/command/data_dir/log_dir)与启动方式解耦:从任意目录 `warden run`、Service 模式(cwd=System32)、桌面版任意 exe 位置,解析结果一致;整目录迁移无需改配置。
- **校验**:name 非空、唯一、字符白名单(禁 `/\:*?"<>|`);command 非空(不预检路径——spawn 失败零重试进 Failed,见 §6);group 不含 `/`(组级 API 路由参数)。坏项**跳过并 warn**(对齐 serviceMgr-tui parser 容错,不因一个坏服务拖垮整体加载)。
- **Default**:`#[serde(default)]` + 手写 `impl Default`,partial 配置安全(对齐 rs-iot `config.rs`)。

## 10. 错误处理(对齐 rs-iot,分层)

- **库层**:`thiserror` enum `WardenError`,`#[from]` 收纳 `io::Error` / `toml::de::Error` / `serde_json::Error` 等,加语义变体(`Config(String)` / `ServiceNotFound` / `InvalidState` / `Conflict`→409 / `NotFound`→404 / `Unauthorized`→401)。
- **binary 层**:`anyhow::Result`(main)。
- **HTTP 边界**:`impl IntoResponse for WardenError` → 返 `{ "error": "<variant>", "message": "<msg>" }` + 合适状态码(NOT_FOUND / CONFLICT / INTERNAL_SERVER_ERROR)。**改进点**:rs-iot 没做 handler 级 `Result + IntoResponse`,warden 补上,handler 可写 `Result<Json<T>, WardenError>`。

## 11. 测试策略(对齐 rs-iot 两层)

- **内联单测**(`#[cfg(test)] mod tests`,在 src 文件内):
  - config 解析 / Default 契约 / 坏项跳过
  - backoff 计算(`initial*factor^(n-1)` 封顶 max)
  - 状态机转换合法性
  - 路径查找优先级
- **集成测试**(`tests/`):
  - `common/mod.rs`:helper 构造 Supervisor + 用跨平台无害命令(`cmd /c ping -t localhost` / `sleep 60` / `ping`)做被监护进程。
  - `supervisor_e2e.rs`:spawn sleep → Running → stop → Stopped;spawn 速退(`cmd /c exit 1`)→ auto_restart=true → Restarting 计数递增 → 超 max_retries → Failed。
  - `api_flow.rs`:`tower::ServiceExt::oneshot` 打 `build_router(state)`:start → GET services 见 Running → stop → Stopped;logs 快照非空;health 200。

## 12. 关键决策与权衡

| 决策 | 选择 | 理由 |
|---|---|---|
| 架构模式 | 自带监护(supervisor)而非 OS 原生服务注册 | rs-iot 三件套(exe / node cmd shim)都不是服务型程序,自带监护可管任意可执行文件;OS 注册能力仅用于注册 daemon 自身(P2) |
| 崩溃重启 | 内置但默认关闭 | 默认不干扰现场调试;每服务可显式开 auto_restart + 配退避 |
| stop 方式 | 优雅信号 + 超时强杀进程树(2026-08-14 起实现) | Linux SIGTERM / Windows `CTRL_BREAK_EVENT`(独立进程组投递)→ `graceful_timeout_secs` → `TerminateJobObject`;每子进程一个 Job Object,无孤儿 |
| 鉴权 | 静态 token(P1) | 无前端本地工具,JWT 太重;P4 加 Web 再升级 |
| 运行态持久化 | 不持久化;**配置文件是唯一数据源**(2026-08-17 重构) | CRUD 经 `config_edit`(toml_edit 保注释)直接写回配置文件;daemon 重启只按 auto_start 拉起(supervisord 语义)。曾有的 runtime overlay + desired_state 已废除,启动时一次性迁移(旧文件改 .bak)——单数据源,删文件即清空,无"幽灵服务" |
| handler 错误 | `Result + IntoResponse` | 比 rs-iot 手写 `Json<Value>` 规整,新项目做改进(规则 6 暴露而非折中) |
| 单 crate(lib+bin)→ workspace | Phase 5 桌面版加入 `desktop/src-tauri` 成员 | 根命令行为不变;TUI 留在根 crate,桌面版 path 依赖复用 lib |
| TUI/Web 接入 | 连 HTTP API | API 契约先行,前端形态可换;TUI 用 reqwest 连本地/远程 API |
| 反代 ACME | 不内置,外部程序托管(D13) | 泛域名必须 DNS-01,凭据管理交 acme.sh/lego;warden 只做消费/检测/续期钩子,详见 PLAN-REVERSE-PROXY.md |

## 13. 参考项目

- **serviceMgr-tui**(Go):OS 原生服务注册 + TUI。借鉴:配置路径查找优先级、坏项跳过容错、服务名字符校验、退出码翻译、UAC 提权思路(P2)、暗色 TUI 交互范式(P3)。
- **rs-iot**(Rust):技术栈与代码风格来源。借鉴:workspace/profile、clap + toml::from_str + serde Default、tracing 多 layer + appender guard、axum build_router + 中间件、include_str! 单页嵌入(warden 未引入 rust-embed)、CancellationToken graceful shutdown、tower oneshot 集成测试范式、thiserror+anyhow 分层。
