//! 配置加载:toml 解析 + Default + 路径查找 + 校验(坏项跳过)。
//!
//! 路径查找优先级(对齐 serviceMgr-tui):
//!   1. `$WARDEN_CONFIG`
//!   2. `<exe_dir>/config/services.toml`
//!   3. `./config/services.toml`
//!   4. 平台标准位置(用户级 config dir)

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::WardenError;
use crate::model::ServiceConfig;

/// 顶层配置。
#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct Config {
    #[serde(default)]
    pub daemon: DaemonConfig,
    #[serde(default, rename = "service")]
    pub services: Vec<ServiceConfig>,
    /// 反向代理段(存在 = 启用;feature 未编译时仅启动 warn 并忽略)。
    /// 无条件解析(D8:配置层无 cfg 分叉,双 feature 形态解析行为一致)。
    #[serde(default)]
    pub proxy: Option<ProxyConfig>,
}

/// daemon 自身配置。
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct DaemonConfig {
    #[serde(default = "default_api_bind")]
    pub api_bind: String,
    #[serde(default)]
    pub auth_token: String,
    /// 操作权限 token:持有者只能查看状态/日志并启停既有服务,不能增删改服务、
    /// 读写服务配置文件、reload、改反代/证书配置(须用 `auth_token`)。None/空 = 未配置。
    #[serde(default)]
    pub operator_token: Option<String>,
    #[serde(default = "default_data_dir")]
    pub data_dir: String,
    #[serde(default = "default_log_dir")]
    pub log_dir: String,
    /// 日志保留天数(0 = 不清理):按文件名日期删除过期轮转日志,
    /// 覆盖 `<data_dir>/logs/<服务>/<日期>.log` 与 `<log_dir>/{warden,proxy-access}.log.<日期>`。
    /// 启用时最小 2 天;未带日期的文件永不删除(见 `retention` 模块)。
    #[serde(default)]
    pub log_retention_days: u32,
    /// 命令路径白名单:非空时,经 API 新增服务、或修改服务时更换 `command`,命令必须是
    /// 规范化的绝对路径且位于任一项之下(目录递归;见 `validate_command_path`)。
    /// 缺省空 = 不限制;只约束 API 写入,配置文件中的既有定义启动时不校验。
    #[serde(default)]
    pub allowed_command_paths: Vec<String>,
    /// 健康检查告警 webhook(状态迁移时 POST JSON;空则仅日志)。
    #[serde(default)]
    pub alert_webhook: Option<String>,
    /// 全局环境变量:注入所有被监护进程(service 同名 key 覆盖全局)。
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// 窗口/标题栏名称(桌面版消费:标题栏与任务栏标题;CLI 忽略)。空 = 默认名。
    #[serde(default)]
    pub title: Option<String>,
}

fn default_api_bind() -> String {
    "127.0.0.1:8789".into()
}
fn default_data_dir() -> String {
    "./data".into()
}
fn default_log_dir() -> String {
    "./logs".into()
}

/// 默认配置文件名(查找链与 CRUD 兜底创建共用;桌面版另用 services.desktop.toml)。
pub const CONFIG_FILE_NAME: &str = "services.toml";

/// 未找到任何配置文件时,CRUD 首次写回的默认创建路径(cwd 下,与查找链第 3 级
/// 一致,后续启动可被重新找到)。
pub fn default_config_create_path() -> PathBuf {
    PathBuf::from("config").join(CONFIG_FILE_NAME)
}

/// 配置基准目录(配置内相对路径的锚点):
/// - 文件不存在 → None(空配置起步不锚定)
/// - 文件在 `<base>/config/` 下 → `<base>`(查找链布局:`../xxx` 相对 base)
/// - 其他位置(如 `$WARDEN_CONFIG` 任意路径) → 文件所在目录
///
/// daemon 启动时把进程 cwd 锚定到这里(`run_app_with_shutdown`/桌面版
/// `daemon::start`):配置内相对 working_dir/command/data_dir/log_dir 与
/// 启动方式(启动目录/Service 的 System32 cwd)解耦,配置随目录整体迁移。
pub fn config_base_dir(cfg_path: &Path) -> Option<PathBuf> {
    if !cfg_path.exists() {
        return None;
    }
    let parent = cfg_path.parent()?;
    if parent.file_name().is_some_and(|n| n == "config") {
        parent.parent().map(Path::to_path_buf)
    } else {
        Some(parent.to_path_buf())
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            api_bind: default_api_bind(),
            auth_token: String::new(),
            operator_token: None,
            data_dir: default_data_dir(),
            log_dir: default_log_dir(),
            log_retention_days: 0,
            allowed_command_paths: Vec::new(),
            alert_webhook: None,
            env: HashMap::new(),
            title: None,
        }
    }
}

// ── 反向代理配置([proxy] 段,无条件解析;引擎在 reverse-proxy feature 下)──

/// 反向代理全局配置。设计见 docs/PLAN-REVERSE-PROXY.md §4.1。
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct ProxyConfig {
    /// 根级域名:auto 路由 = <subdomain>.<domain>。
    #[serde(default)]
    pub domain: Option<String>,
    /// HTTP 监听地址;缺省/空 = 不监听。
    #[serde(default)]
    pub http_bind: Option<String>,
    /// HTTPS 监听地址(P2 起;P0/P1 解析但不消费)。
    #[serde(default)]
    pub https_bind: Option<String>,
    /// 上游连接超时(仅约束连接建立,不约束请求/响应全程——SSE/大文件不应被误杀)。
    #[serde(default = "default_proxy_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    /// 全局缺省:转发时 Host 重写为上游;true = 保留客户端 Host。
    #[serde(default)]
    pub preserve_host: bool,
    /// 显式路由表(与 auto 并存时显式优先)。
    #[serde(default, rename = "route")]
    pub routes: Vec<ProxyRoute>,
    /// HTTPS 监听的证书链(PEM;P2 TLS 终止,与 key_file 成对)。
    #[serde(default)]
    pub cert_file: Option<String>,
    /// HTTPS 监听的私钥(PEM;与 cert_file 成对)。
    #[serde(default)]
    pub key_file: Option<String>,
    /// https 上游的自定义 CA(PEM;内网私有 CA 场景,缺省用 webpki 内置根)。
    #[serde(default)]
    pub upstream_ca_file: Option<String>,
    /// 证书到期检测与可选续期(P3;外部托管协同,ACME 流程不在 warden 内)。
    #[serde(default)]
    pub acme: AcmeConfig,
}

/// P3:证书到期检测 + P6 编排器配置([proxy.acme])。
/// 编排器配置完整(email + dns_provider)时自动续期由 warden 驱动 lego,
/// `renew_command` 被忽略(避免双重驱动,决策 C5);DNS 凭据不入本段
/// (独立 0600 的 acme.env,决策 C3)。
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct AcmeConfig {
    /// 剩余天数低于此值 → 告警(tracing + alert_webhook);缺省 21。
    #[serde(default = "default_expire_warn_days")]
    pub expire_warn_days: u32,
    /// 可选:到期前 warden 主动执行的外部续期命令(带超时与日志捕获);
    /// 未配置则完全依赖外部托管侧(1Panel/acme.sh)自续期。
    /// lego 编排配置完整时被忽略(C5 优先级)。
    #[serde(default)]
    pub renew_command: Option<String>,
    /// 编排器:显式 lego 二进制路径;None = 自动检测(`<data_dir>/bin/` → PATH,C2)。
    #[serde(default)]
    pub lego_path: Option<String>,
    /// ACME 账户邮箱(编排器签发/续期用;与 lego 账号绑定,按 --path 存储在 lego 侧)。
    #[serde(default)]
    pub email: Option<String>,
    /// ACME 目录:lego shortcode(letsencrypt / letsencryptstaging)或 directory URL。
    #[serde(default = "default_acme_server")]
    pub server: String,
    /// lego `--dns` 的 DNS provider 名(如 tencentcloud;凭据经 acme.env 注入,C4)。
    #[serde(default)]
    pub dns_provider: Option<String>,
    /// 凭据文件路径;None = `<配置文件目录>/acme.env`(C3;unix 0600,不入主配置)。
    #[serde(default)]
    pub env_file: Option<String>,
    /// 剩余天数低于此值 → 编排器自动续期(lego renew);0 = 关闭自动续期(C5)。
    #[serde(default = "default_acme_renew_days")]
    pub renew_days: u32,
    /// 自动安装 lego 的版本规格:空/`latest` = GitHub latest;`5`/`v5` = 主版本
    /// 跟踪(该主版本最新);`v5.5.2` = 精确 tag。**建议固定主版本**——lego
    /// 大版本有过破坏性变化(v4→v5 CLI 重排/provider 更名),编排命令形态
    /// 按固定主版本验证。仅配置文件定义(不经 Web 设置面)。
    #[serde(default)]
    pub lego_version: Option<String>,
    /// 备用下载镜像 URL 模板,含 `{tag}` 与 `{asset}` 占位符(如
    /// `https://gh-proxy.com/https://github.com/go-acme/lego/releases/download/{tag}/{asset}`)。
    /// GitHub 直连失败时按模板重试;空 = 无备用。仅配置文件定义。
    #[serde(default)]
    pub lego_mirror: Option<String>,
}

impl Default for AcmeConfig {
    fn default() -> Self {
        Self {
            expire_warn_days: default_expire_warn_days(),
            renew_command: None,
            lego_path: None,
            email: None,
            server: default_acme_server(),
            dns_provider: None,
            env_file: None,
            renew_days: default_acme_renew_days(),
            lego_version: None,
            lego_mirror: None,
        }
    }
}

fn default_acme_server() -> String {
    "letsencrypt".to_string()
}

fn default_acme_renew_days() -> u32 {
    30
}

fn default_expire_warn_days() -> u32 {
    21
}

fn default_proxy_connect_timeout_ms() -> u64 {
    5000
}

/// 单条显式路由:精确 host 或 `*.` 单层通配;`to`/`service` 二选一。
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct ProxyRoute {
    /// 精确 host(如 `fs2.opc.dongx.site`)或单层通配(`*.opc.dongx.site`)。
    pub host: String,
    /// 显式上游(http/https URI)。
    #[serde(default)]
    pub to: Option<String>,
    /// 引用被监护服务名(上游 = 该服务 ui_url,请求时经 snapshot 解析)。
    #[serde(default)]
    pub service: Option<String>,
    /// 路由级 Host 保留覆盖(None = 用全局 preserve_host)。
    #[serde(default)]
    pub preserve_host: Option<bool>,
}

/// 规范化 [proxy] 段:domain 与路由 host 小写化存储(匹配层统一小写比较,幂等);
/// 服务的 subdomain 同步小写化(校验按小写判断,存储须对齐——引擎把请求 Host
/// 小写后与标签比对,原样存大写会静默 miss)。
pub fn normalize_config(mut cfg: Config) -> Config {
    if let Some(p) = &mut cfg.proxy {
        p.domain = p.domain.take().map(|d| d.to_lowercase());
        for r in &mut p.routes {
            r.host = r.host.to_lowercase();
        }
    }
    for svc in &mut cfg.services {
        if let Some(sd) = &mut svc.subdomain {
            *sd = sd.to_lowercase();
        }
    }
    cfg
}

/// 校验 [proxy] 段(服务引用按 cfg 自身服务名表)。
pub fn validate_config(cfg: &Config) -> Vec<String> {
    let names: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
    validate_config_with_services(cfg, &names)
}

/// 校验 [proxy] 段(纯函数,坏项 warn 不致命——返回告警文案供调用方记日志,
/// 路由保留不剔除,引擎侧自行容忍)。校验清单见设计 §4.1。
pub fn validate_config_with_services(cfg: &Config, service_names: &[&str]) -> Vec<String> {
    let Some(p) = &cfg.proxy else {
        return Vec::new();
    };
    let mut warns = Vec::new();
    let bind_empty = |b: &Option<String>| b.as_deref().map_or(true, |s| s.is_empty());
    if bind_empty(&p.http_bind) && bind_empty(&p.https_bind) {
        warns.push("[proxy] http_bind 与 https_bind 均为空,反代无监听地址".into());
    }
    // TLS 证书对完整性(P2):https_bind 启用须有成对 cert/key;只配一半无法构建 acceptor
    let cert_empty = p.cert_file.as_deref().map_or(true, |s| s.is_empty());
    let key_empty = p.key_file.as_deref().map_or(true, |s| s.is_empty());
    if !bind_empty(&p.https_bind) && (cert_empty || key_empty) {
        warns.push(
            "[proxy] https_bind 已配置但 cert_file/key_file 证书对缺失或不成对,TLS 监听无法启动(降级 http 直转)"
                .into(),
        );
    }
    if (cert_empty ^ key_empty) && bind_empty(&p.https_bind) {
        warns.push(
            "[proxy] cert_file 与 key_file 须成对配置(当前只配其一,https_bind 未配置则不生效)"
                .into(),
        );
    }
    if let Some(d) = p.domain.as_deref() {
        if d.is_empty() || d.contains(['/', '\\', ':', '*']) {
            warns.push(format!(
                "[proxy] domain '{d}' 非法(须为纯域名,无 path/端口/通配符;auto 路由整体不可用)"
            ));
        }
    }
    let mut seen = HashSet::new();
    for r in &p.routes {
        warns.extend(validate_proxy_route(r, p.domain.as_deref(), service_names));
        if !seen.insert(r.host.clone()) {
            warns.push(format!("路由 host '{}' 重复", r.host));
        }
    }
    // auto 暴露的服务检查(domain 未配时 auto 整体不可用,不产生误导性告警)
    if p.domain.is_some() {
        let mut labels = HashSet::new();
        for svc in &cfg.services {
            if !svc.proxy {
                continue;
            }
            if svc.ui_url.as_deref().map_or(true, |u| u.is_empty()) {
                warns.push(format!(
                    "服务 '{}':proxy = true 但未配置 ui_url,不进 auto 路由",
                    svc.name
                ));
            }
            let label = svc
                .subdomain
                .clone()
                .unwrap_or_else(|| svc.name.clone())
                .to_lowercase();
            if label.is_empty()
                || !label
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            {
                warns.push(format!(
                    "服务 '{}':auto 路由标签 '{label}' 不满足 [a-z0-9]+,不暴露",
                    svc.name
                ));
                continue; // 非法标签不暴露,不参与冲突检查
            }
            if !labels.insert(label.clone()) {
                warns.push(format!(
                    "服务 '{}':auto 路由标签 '{label}' 与其他服务冲突(同一子域命中非确定)",
                    svc.name
                ));
            }
        }
    }
    warns
}

/// 校验单条显式路由(纯函数;全量校验与运行时 CRUD 共用)。
/// 查重不在内(需要全表上下文,由调用方负责)。
pub fn validate_proxy_route(
    r: &ProxyRoute,
    domain: Option<&str>,
    service_names: &[&str],
) -> Vec<String> {
    let mut warns = Vec::new();
    if r.host.is_empty() {
        warns.push("路由 host 为空(须为域名或 '*.' 通配)".into());
    } else if r.host.contains('/') || r.host.contains('\\') {
        warns.push(format!("路由 '{}':host 禁 path 部分", r.host));
    } else if r.host.contains(':') {
        warns.push(format!(
            "路由 '{}':host 禁端口(请求 Host 匹配前已剥端口,带端口的 host 永不命中)",
            r.host
        ));
    } else if r.host.contains('*') && !r.host.starts_with("*.") {
        warns.push(format!("路由 '{}':通配仅支持 '*.' 前缀形态(单层)", r.host));
    } else {
        // 字符白名单(通配剥前缀后判断):空格等垃圾字符永不匹配任何请求 Host
        let body = r.host.strip_prefix("*.").unwrap_or(&r.host);
        if !body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        {
            warns.push(format!(
                "路由 '{}':host 含非法字符(仅允许字母/数字/点/连字符)",
                r.host
            ));
        }
    }
    // to / service 二选一且必填其一
    match (&r.to, &r.service) {
        (Some(_), Some(_)) => {
            warns.push(format!("路由 '{}':to 与 service 二选一(同时配置)", r.host));
        }
        (None, None) => {
            warns.push(format!("路由 '{}':to 与 service 二选一(均未配置)", r.host));
        }
        _ => {}
    }
    if let Some(to) = &r.to {
        if !valid_upstream_uri(to) {
            warns.push(format!(
                "路由 '{}':to 必须是合法的 http/https URI:{to}",
                r.host
            ));
        }
    }
    // 通配仅允许前缀 `*.` 且只匹配单层子域:单根域 + 单张通配证书模型(D9/D10)
    // 下,配置层只认 `*.<domain>`;引擎匹配更通用(最长后缀),不在此限制
    if let Some(suffix) = r.host.strip_prefix("*.") {
        match domain {
            Some(d) if suffix == d => {}
            Some(d) => warns.push(format!(
                "路由 '{}':通配仅支持单层子域 '*.{d}'(与 [proxy] domain 对齐)",
                r.host
            )),
            None => warns.push(format!("路由 '{}':通配路由需要 [proxy] domain", r.host)),
        }
    }
    if let Some(svc) = &r.service {
        if !service_names.contains(&svc.as_str()) {
            warns.push(format!("路由 '{}' 引用的服务 '{svc}' 不存在", r.host));
        }
    }
    warns
}

/// 上游 URI 粗校验:必须 http/https 绝对地址且 authority 非空(warn 级,
/// 转发层在 P1 会再按 URI 正式解析)。
fn valid_upstream_uri(s: &str) -> bool {
    match s
        .strip_prefix("http://")
        .or_else(|| s.strip_prefix("https://"))
    {
        Some(auth) => !auth.is_empty() && !auth.contains(' ') && !auth.starts_with('/'),
        None => false,
    }
}

/// 服务名禁用字符(文件系统 / 路径 / Windows 服务名不安全)。
const NAME_FORBIDDEN: &[char] = &['/', '\\', ':', '*', '?', '"', '<', '>', '|'];

/// 校验单个服务配置(运行时 CRUD 复用)。返回 Err(msg) 的项会被跳过。
pub fn validate_service(svc: &ServiceConfig, seen: &mut HashSet<String>) -> Result<(), String> {
    if svc.name.trim().is_empty() {
        return Err("name 为空".into());
    }
    if svc.name.chars().any(|c| NAME_FORBIDDEN.contains(&c)) {
        return Err(format!(
            "name '{}' 含禁用字符(禁用 / \\ : * ? \" < > |)",
            svc.name
        ));
    }
    if !seen.insert(svc.name.clone()) {
        return Err(format!("name '{}' 重复", svc.name));
    }
    if svc.command.trim().is_empty() {
        return Err(format!("service '{}' 的 command 为空", svc.name));
    }
    // 组名用于组级 API 路径参数(/api/v1/groups/{group}/start),含 '/' 会破坏路由
    if let Some(g) = &svc.group {
        if g.contains('/') {
            return Err(format!(
                "service '{}' 的 group '{g}' 含禁用字符 '/'",
                svc.name
            ));
        }
    }
    Ok(())
}

/// 检查环境变量值是否疑似把 TOML 语法引号误写进了值——如配置写
/// `KEY = "\"data\""` 时值的实际内容是 `"data"`(含字面引号),子进程
/// 拿去拼路径/参数会产生非法路径(Windows 直接报语法不正确)。
///
/// 仅告警不拒绝:值含引号并非语法非法,极端场景(密码等)可能合法;
/// 但「以引号字符开头且结尾」几乎必是配置笔误。按键序遍历保证告警
/// 顺序确定(HashMap 迭代序随机,便于日志对照与测试断言)。
pub fn env_value_warnings(env: &HashMap<String, String>, owner: &str) -> Vec<String> {
    let mut keys: Vec<&String> = env.keys().collect();
    keys.sort();
    keys.into_iter()
        .filter_map(|k| {
            let v = &env[k];
            let wrapped = v.len() >= 2
                && ((v.starts_with('"') && v.ends_with('"'))
                    || (v.starts_with('\'') && v.ends_with('\'')));
            wrapped.then(|| {
                format!(
                    "{owner} 环境变量 {k} 的值以引号开头/结尾:{v}\
                     ——引号是 TOML 语法、不属于值本身,请确认是否误写(值应为裸内容,如 data 而非 \"data\")"
                )
            })
        })
        .collect()
}

/// 命令路径白名单校验(纯函数;`allowed` 为空 = 未启用,直接通过)。
///
/// - **启用条件是原始列表非空**:其中不是规范化绝对路径的项无效;有效项为 0 时一律拒绝
///   (宁可拒绝,不可静默退化为「不限制」)。
/// - 匹配按路径分量(`Path::components()`):命令须等于某允许项或位于其目录之下。
///   字符串前缀会误放行(`/opt/app` ↔ `/opt/application/x`),故不用。
/// - 命令须为规范化的绝对路径:裸命令名(经 PATH 查找)与相对路径无法判定实际路径;
///   含 `..` 或末尾斜杠的也不接受。
/// - 词法比较:不解析符号链接、不展开 `~` 与环境变量、不支持通配符;
///   Windows 不区分大小写,其余平台区分。
pub fn validate_command_path(command: &str, allowed: &[String]) -> Result<(), String> {
    if allowed.is_empty() {
        return Ok(());
    }
    let roots: Vec<PathBuf> = allowed.iter().filter_map(|a| normalized_abs(a)).collect();
    if roots.is_empty() {
        return Err(format!(
            "命令路径受限(allowed_command_paths 已配置 {} 项),但没有一项是合法的绝对路径,\
             已拒绝所有经 API 新增服务或更换命令的操作。请把允许项改为绝对路径\
             (不含 ..;不展开 ~ 与环境变量),或清空该列表以关闭限制",
            allowed.len()
        ));
    }
    let cmd = normalized_abs(command)
        .filter(|_| !command.chars().last().is_some_and(std::path::is_separator))
        .ok_or_else(|| {
            format!(
                "命令路径受限(allowed_command_paths 已配置):命令 '{command}' 不是规范化的绝对路径。\
                 裸命令名经 PATH 查找、相对路径按配置目录解析,无法判定实际路径;\
                 也不接受含 .. 或末尾斜杠的写法。请改为绝对路径"
            )
        })?;
    if !roots.iter().any(|root| is_same_or_under(&cmd, root)) {
        let list = roots
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("、");
        return Err(format!(
            "命令路径受限(allowed_command_paths 已配置):命令 '{}' 不在允许范围内。\
             当前允许:{list}。如确需放行,请在 [daemon] allowed_command_paths 中追加其所在目录或完整路径",
            cmd.display()
        ));
    }
    Ok(())
}

/// 规范化的绝对路径:须 `is_absolute()` 且不含 `..` 段(`.` 与重复分隔符由
/// `components()` 吸收,末尾斜杠被丢弃)。不合规返回 None。
fn normalized_abs(p: &str) -> Option<PathBuf> {
    let path = Path::new(p);
    if !path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for c in path.components() {
        if matches!(c, Component::ParentDir) {
            return None;
        }
        out.push(c.as_os_str());
    }
    Some(out)
}

/// `path == root` 或 `path` 位于 `root` 目录之下(按路径分量逐项比较)。
fn is_same_or_under(path: &Path, root: &Path) -> bool {
    let mut path = path.components();
    root.components()
        .all(|r| path.next().is_some_and(|c| component_eq(c, r)))
}

/// 路径分量相等比较:Windows 文件系统不区分大小写,其余平台区分。
fn component_eq(a: Component, b: Component) -> bool {
    let (a, b) = (a.as_os_str(), b.as_os_str());
    if cfg!(windows) {
        str::eq_ignore_ascii_case(&a.to_string_lossy(), &b.to_string_lossy())
    } else {
        a == b
    }
}

/// `[daemon]` 鉴权与命令白名单的配置告警(纯函数,按键序/配置序输出,顺序确定)。
///
/// 调用方:`serve_with_shutdown`(启动路径,唯一一次)与 `routes_service::reload`
/// (reload 时可见);不放在 `Config::validate`,避免反代面板/证书探测等每次重读
/// 配置都重复刷屏,也避免桌面版启动时 validate 与 serve 各发一遍。
pub fn daemon_auth_warnings(d: &DaemonConfig) -> Vec<String> {
    let mut warns = Vec::new();
    if d.operator_token.as_deref() == Some("") {
        warns.push("[daemon] operator_token 为空字符串:按未配置处理".into());
    }
    if let Some(operator) = d.operator_token.as_deref().filter(|t| !t.is_empty()) {
        if d.auth_token.is_empty() {
            warns.push(
                "[daemon] auth_token 为空:鉴权未启用,operator_token 不生效(所有请求均视为全功能)"
                    .into(),
            );
        } else if operator == d.auth_token.as_str() {
            warns.push(
                "[daemon] operator_token 与 auth_token 相同:该 token 按全功能处理,操作权限限制不生效;请换一个不同的随机值"
                    .into(),
            );
        }
    }
    for a in d
        .allowed_command_paths
        .iter()
        .filter(|a| normalized_abs(a).is_none())
    {
        warns.push(format!(
            "[daemon] allowed_command_paths 中的 '{a}' 不是规范化的绝对路径,已忽略\
             (须为绝对路径且不含 ..;不展开 ~ 与环境变量)"
        ));
    }
    warns
}

impl Config {
    /// 解析 toml 字符串 + 规范化 + 校验(坏项跳过并 warn,不致命)。
    pub fn parse(s: &str) -> Result<Self, WardenError> {
        let mut cfg: Config = normalize_config(toml::from_str(s)?);
        cfg.validate();
        Ok(cfg)
    }

    /// 校验:剔除坏服务项(warn),保留有效项;[proxy] 坏项 warn 但保留。
    fn validate(&mut self) {
        let mut seen = HashSet::new();
        let original = std::mem::take(&mut self.services);
        for svc in original {
            match validate_service(&svc, &mut seen) {
                Ok(()) => {
                    for w in
                        env_value_warnings(&svc.environment, &format!("service '{}'", svc.name))
                    {
                        tracing::warn!("[config] {w}");
                    }
                    self.services.push(svc);
                }
                Err(e) => tracing::warn!("[config] 跳过无效服务项:{e}"),
            }
        }
        for w in env_value_warnings(&self.daemon.env, "[daemon] env") {
            tracing::warn!("[config] {w}");
        }
        // 注意:`daemon_auth_warnings` 与 `retention_days_warning` 不在此处记录——
        // 反代面板/证书探测会反复 `Config::load` 重读本文件,放这里会每次刷屏;
        // 改由启动路径(serve_with_shutdown / spawn_log_retention)与 reload 各记一次。
        for e in validate_config(self) {
            tracing::warn!("[config] [proxy] {e}");
        }
    }

    /// 按路径查找规则定位配置文件,返回首个存在的路径。
    pub fn find_config_path() -> Option<PathBuf> {
        // 1. $WARDEN_CONFIG
        if let Ok(p) = std::env::var("WARDEN_CONFIG") {
            let p = PathBuf::from(p);
            if p.exists() {
                return Some(p);
            }
        }
        // 2. <exe_dir>/config/services.toml
        if let Some(exe) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
        {
            let p = exe.join("config").join(CONFIG_FILE_NAME);
            if p.exists() {
                return Some(p);
            }
        }
        // 3. ./config/services.toml
        let p = default_config_create_path();
        if p.exists() {
            return Some(p);
        }
        // 4. 平台标准位置(用户级)
        if let Some(proj) = directories::ProjectDirs::from("io", "warden", "warden") {
            let p = proj.config_dir().join(CONFIG_FILE_NAME);
            if p.exists() {
                return Some(p);
            }
        }
        None
    }

    /// 加载:指定路径优先(必须存在),否则按规则查找。
    pub fn load(path: Option<&Path>) -> Result<Self, WardenError> {
        let resolved = match path {
            Some(p) if p.exists() => p.to_path_buf(),
            Some(p) => {
                return Err(WardenError::Config(format!(
                    "配置文件不存在:{}",
                    p.display()
                )))
            }
            None => Self::find_config_path().ok_or_else(|| {
                WardenError::Config(
                    "未找到配置文件(已尝试 $WARDEN_CONFIG / exe_dir / cwd / 平台标准位置)".into(),
                )
            })?,
        };
        let s = std::fs::read_to_string(&resolved)
            .map_err(|e| WardenError::Config(format!("读取 {}: {e}", resolved.display())))?;
        tracing::info!("[config] 加载 {}", resolved.display());
        Self::parse(&s)
    }

    /// 把 `[daemon] env` 全局环境变量烘入每个服务的 environment:
    /// 仅插入服务未定义的 key(service 同名 key 覆盖全局,经典 supervisor 语义)。
    /// 烘入后 spawn/API/序列化全链路自然生效;操作幂等。
    pub fn apply_daemon_env(&mut self) {
        if self.daemon.env.is_empty() {
            return;
        }
        for svc in &mut self.services {
            for (k, v) in &self.daemon.env {
                svc.environment
                    .entry(k.clone())
                    .or_insert_with(|| v.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_empty() {
        let cfg = Config::default();
        assert!(cfg.services.is_empty());
        assert_eq!(cfg.daemon.api_bind, "127.0.0.1:8789");
        assert_eq!(cfg.daemon.auth_token, "");
    }

    #[test]
    fn parse_minimal_service_uses_defaults() {
        let toml = r#"
[[service]]
name = "a"
command = "/bin/true"
"#;
        let cfg = Config::parse(toml).unwrap();
        assert_eq!(cfg.services.len(), 1);
        let s = &cfg.services[0];
        assert_eq!(s.name, "a");
        assert!(!s.auto_start); // 默认 false
        assert!(!s.auto_restart); // 默认 false
        assert_eq!(s.restart.max_retries, 3); // 默认 RestartPolicy
        assert_eq!(s.restart.backoff_initial_ms, 1000);
        assert!(s.health.is_none());
    }

    #[test]
    fn skips_empty_name_and_duplicate() {
        let toml = r#"
[[service]]
name = "a"
command = "/bin/true"

[[service]]
name = ""
command = "/bin/false"

[[service]]
name = "a"
command = "/bin/echo"
"#;
        let cfg = Config::parse(toml).unwrap();
        // a 有效;空 name 跳过;重复 a 跳过
        assert_eq!(cfg.services.len(), 1);
        assert_eq!(cfg.services[0].name, "a");
        assert_eq!(cfg.services[0].command, "/bin/true");
    }

    #[test]
    fn skips_name_with_forbidden_chars() {
        let toml = r#"
[[service]]
name = "a/b"
command = "/bin/true"

[[service]]
name = "c"
command = "/bin/true"
"#;
        let cfg = Config::parse(toml).unwrap();
        assert_eq!(cfg.services.len(), 1);
        assert_eq!(cfg.services[0].name, "c");
    }

    #[test]
    fn env_quoted_value_warns_but_keeps_service() {
        // 值里误写 TOML 语法引号(实际值 = "data",含字面引号):
        // 只告警不跳过——服务仍应存活,告警文案应指向具体 key。
        let toml = r#"
[[service]]
name = "a"
command = "/bin/true"
environment = { K = "\"data\"" }
"#;
        let cfg = Config::parse(toml).unwrap();
        assert_eq!(cfg.services.len(), 1, "引号值是告警项,不应整项跳过");
        let warns = env_value_warnings(&cfg.services[0].environment, "service 'a'");
        assert!(
            warns.iter().any(|w| w.contains('K') && w.contains("data")),
            "{warns:?}"
        );
    }

    #[test]
    fn env_value_warnings_detects_and_no_false_positives() {
        let mk = |v: &str| HashMap::from([("K".to_string(), v.to_string())]);
        // 双引号/单引号包裹整值 → 命中
        assert_eq!(env_value_warnings(&mk("\"data\""), "t").len(), 1);
        assert_eq!(env_value_warnings(&mk("'data'"), "t").len(), 1);
        // 裸值 / 单侧引号 / 单个引号字符 / 中文值 → 不误报
        assert!(env_value_warnings(&mk("data"), "t").is_empty());
        assert!(env_value_warnings(&mk("a\"b"), "t").is_empty());
        assert!(env_value_warnings(&mk("\""), "t").is_empty());
        assert!(env_value_warnings(&mk("路径值"), "t").is_empty());
        // 告警文案含 owner 与 key,便于定位
        let warns = env_value_warnings(&mk("\"v\""), "service 'x'");
        assert!(
            warns[0].contains("service 'x'") && warns[0].contains('K'),
            "{}",
            warns[0]
        );
    }

    #[test]
    fn daemon_env_quoted_value_warns() {
        let env = HashMap::from([("TZ".to_string(), "\"Shanghai\"".to_string())]);
        let warns = env_value_warnings(&env, "[daemon] env");
        assert!(
            warns
                .iter()
                .any(|w| w.contains("[daemon] env") && w.contains("TZ")),
            "{warns:?}"
        );
    }

    #[test]
    fn restart_policy_override() {
        let toml = r#"
[[service]]
name = "a"
command = "/bin/true"
restart = { max_retries = 5, backoff_initial_ms = 500, backoff_max_ms = 30000, backoff_factor = 3.0, restart_window_secs = 120 }
"#;
        let cfg = Config::parse(toml).unwrap();
        let r = &cfg.services[0].restart;
        assert_eq!(r.max_retries, 5);
        assert_eq!(r.backoff_factor, 3.0);
        assert_eq!(r.backoff_max_ms, 30000);
    }

    /// 意图:RestartPolicy 全字段解析(mode / expected_exit_codes /
    /// max_retries / 退避参数)直读正确,配套子进程自升级场景。
    /// 缺这些字段的旧配置 → 走 Default 兜底,单测已由 `restart_policy_override`
    /// 默认值侧覆盖(mode 缺省 Always / expected_exit_codes 缺省 vec![0])。
    #[test]
    fn restart_policy_with_unexpected_mode_parses() {
        // 多行 inline table 见 SERVICESAMPLE 转储(existing 风格)。toml 0.8
        // 不支持 inline table 跨行——必须单行。
        let toml = r#"
[[service]]
name = "a"
command = "/bin/true"
auto_restart = true
restart = { mode = "unexpected", expected_exit_codes = [0, 130], max_retries = 5, backoff_initial_ms = 500, backoff_max_ms = 30000, backoff_factor = 3.0, restart_window_secs = 120 }
"#;
        let cfg = Config::parse(toml).unwrap();
        let r = &cfg.services[0].restart;
        assert_eq!(r.mode, crate::model::RestartMode::Unexpected);
        assert_eq!(r.expected_exit_codes, vec![0, 130]);
        assert_eq!(r.max_retries, 5);
        assert_eq!(r.backoff_factor, 3.0);
    }

    #[test]
    fn daemon_section_defaults_when_absent() {
        let toml = "[[service]]\nname=\"a\"\ncommand=\"/bin/true\"\n";
        let cfg = Config::parse(toml).unwrap();
        assert_eq!(cfg.daemon.api_bind, "127.0.0.1:8789");
        assert_eq!(cfg.daemon.data_dir, "./data");
        assert_eq!(cfg.daemon.log_retention_days, 0);
        assert_eq!(cfg.daemon.operator_token, None);
        assert!(cfg.daemon.allowed_command_paths.is_empty());
    }

    #[test]
    fn daemon_section_explicit() {
        let toml = r#"
[daemon]
api_bind = "0.0.0.0:9999"
auth_token = "secret"
operator_token = "oper"
data_dir = "/var/warden"
log_dir = "/var/log/warden"
log_retention_days = 14
allowed_command_paths = ["/opt/app", "/usr/local/bin/tool"]

[[service]]
name = "a"
command = "/bin/true"
"#;
        let cfg = Config::parse(toml).unwrap();
        assert_eq!(cfg.daemon.api_bind, "0.0.0.0:9999");
        assert_eq!(cfg.daemon.auth_token, "secret");
        assert_eq!(cfg.daemon.operator_token.as_deref(), Some("oper"));
        assert_eq!(cfg.daemon.data_dir, "/var/warden");
        assert_eq!(cfg.daemon.log_retention_days, 14);
        assert_eq!(
            cfg.daemon.allowed_command_paths,
            vec!["/opt/app".to_string(), "/usr/local/bin/tool".to_string()]
        );
    }

    /// 测试用绝对路径(跨平台:Windows 上 `/x` 不是绝对路径,统一挂在临时目录下;
    /// 统一成正斜杠,便于拼接与断言)。
    fn abs(parts: &[&str]) -> String {
        let mut p = std::env::temp_dir();
        for x in parts {
            p.push(x);
        }
        p.to_string_lossy().replace('\\', "/")
    }

    #[test]
    fn validate_command_path_is_off_when_allowlist_empty() {
        assert_eq!(validate_command_path("socat", &[]), Ok(()));
        assert_eq!(validate_command_path("./relative/app", &[]), Ok(()));
    }

    /// 意图:目录项递归放行其下任意路径;文件项只放行该文件;末尾斜杠与重复分隔符归一化。
    #[test]
    fn validate_command_path_accepts_absolute_command_under_allowed_dir_or_file() {
        let dir = abs(&["opt", "app"]);
        let file = abs(&["opt", "app", "exe"]);
        assert_eq!(
            validate_command_path(
                &abs(&["opt", "app", "bin", "x"]),
                std::slice::from_ref(&dir)
            ),
            Ok(())
        );
        assert_eq!(
            validate_command_path(&dir, std::slice::from_ref(&dir)),
            Ok(())
        );
        assert_eq!(
            validate_command_path(&file, std::slice::from_ref(&file)),
            Ok(())
        );
        assert!(validate_command_path(&abs(&["opt", "app", "other"]), &[file]).is_err());
        assert_eq!(
            validate_command_path(&format!("{dir}//bin/x"), &[format!("{dir}/")]),
            Ok(())
        );
    }

    /// 意图:按路径分量比较——`/opt/app` 不得连带放行 `/opt/application/x`(字符串前缀的经典错误)。
    #[test]
    fn validate_command_path_rejects_sibling_with_same_string_prefix() {
        let dir = abs(&["opt", "app"]);
        let err = validate_command_path(
            &abs(&["opt", "application", "x"]),
            std::slice::from_ref(&dir),
        )
        .unwrap_err();
        assert!(err.contains("不在允许范围"), "{err}");
        // 错误文案里的路径由 Path::display() 按平台分隔符输出(Windows 为 \),dir 是 / 写法
        assert!(
            err.replace('\\', "/").contains(&dir),
            "原因须列出当前允许项:{err}"
        );
    }

    /// 意图:裸命令名、相对路径、空串、含 `..`、末尾斜杠——受限模式下路径无法判定,一律拒绝并说明。
    #[test]
    fn validate_command_path_rejects_non_absolute_or_unnormalized_command() {
        let dir = abs(&["opt", "app"]);
        for cmd in [
            "socat".to_string(),
            "./app".to_string(),
            String::new(),
            abs(&["opt", "app", "..", "etc", "x"]),
            format!("{dir}/x/"),
        ] {
            let err = validate_command_path(&cmd, std::slice::from_ref(&dir)).unwrap_err();
            assert!(err.contains("绝对路径"), "{cmd}: {err}");
        }
    }

    /// 意图:允许项全部无效时不得退化为「不限制」——一律拒绝并说明(fail-closed)。
    #[test]
    fn validate_command_path_fails_closed_when_every_entry_is_invalid() {
        let err = validate_command_path(&abs(&["opt", "app"]), &["relative".into(), String::new()])
            .unwrap_err();
        assert!(err.contains("没有一项是合法"), "{err}");
    }

    #[test]
    fn daemon_auth_warnings_reports_invalid_allowlist_entries_only() {
        let mut d = DaemonConfig::default();
        assert!(daemon_auth_warnings(&d).is_empty());
        d.allowed_command_paths = vec![
            abs(&["opt", "app"]),
            "relative".into(),
            format!("{}/", abs(&["opt", "bin"])),
        ];
        let warns = daemon_auth_warnings(&d);
        assert_eq!(
            warns.len(),
            1,
            "末尾斜杠的允许项合法,只有 relative 应被告警:{warns:?}"
        );
        assert!(warns[0].contains("relative"), "{}", warns[0]);
    }

    /// 意图:token 配置的三种疏漏各出一条告警——operator 为空串、与 auth_token 相同、
    /// auth_token 为空(此时没有鉴权,operator 不生效);配置正常时不出告警。
    #[test]
    fn daemon_auth_warnings_reports_token_misconfiguration() {
        let mut d = DaemonConfig::default();
        assert!(daemon_auth_warnings(&d).is_empty(), "都未配置:无告警");
        d.auth_token = "admin".into();
        d.operator_token = Some("oper".into());
        assert!(daemon_auth_warnings(&d).is_empty(), "配置正常:无告警");

        d.operator_token = Some(String::new());
        let warns = daemon_auth_warnings(&d);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(warns[0].contains("空字符串"), "{}", warns[0]);

        d.operator_token = Some("admin".into());
        let warns = daemon_auth_warnings(&d);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(warns[0].contains("相同"), "{}", warns[0]);

        d.auth_token = String::new();
        let warns = daemon_auth_warnings(&d);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(warns[0].contains("不生效"), "{}", warns[0]);
    }

    #[cfg(windows)]
    #[test]
    fn validate_command_path_is_case_insensitive_on_windows() {
        let dir = abs(&["OPT", "App"]);
        assert_eq!(
            validate_command_path(&abs(&["opt", "APP", "x"]), &[dir]),
            Ok(())
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn validate_command_path_is_case_sensitive_outside_windows() {
        let dir = abs(&["OPT", "App"]);
        assert!(validate_command_path(&abs(&["opt", "App", "x"]), &[dir]).is_err());
    }

    /// 意图:Unix 上反斜杠是合法文件名字符,不是路径分隔符——末尾反斜杠不得误判为末尾斜杠。
    #[cfg(not(windows))]
    #[test]
    fn validate_command_path_allows_trailing_backslash_on_unix() {
        let dir = abs(&["opt", "app"]);
        let cmd = format!("{dir}/tool\\");
        assert_eq!(
            validate_command_path(&cmd, std::slice::from_ref(&dir)),
            Ok(())
        );
    }

    #[test]
    fn invalid_toml_returns_error() {
        let res = Config::parse("this is not = = valid toml [[[[");
        assert!(res.is_err());
    }

    #[test]
    fn daemon_title_parse_and_default() {
        // 缺省 None(桌面版前端回退默认名;CLI 不消费此字段)
        let cfg = Config::parse("[daemon]\napi_bind = \"127.0.0.1:0\"\n").unwrap();
        assert!(cfg.daemon.title.is_none());
        let cfg =
            Config::parse("[daemon]\napi_bind = \"127.0.0.1:0\"\ntitle = \"rs-iot 现场监护\"\n")
                .unwrap();
        assert_eq!(cfg.daemon.title.as_deref(), Some("rs-iot 现场监护"));
    }

    /// 意图:配置内相对路径必须锚定配置所在基准目录,与启动 cwd 无关——
    /// config 子目录剥一层(`<base>/config/x.toml` → `<base>`,查找链布局)、
    /// 平级文件取所在目录($WARDEN_CONFIG 任意位置)、不存在不锚定、嵌套只剥一层。
    #[test]
    fn config_base_dir_anchors_relative_paths() {
        let tmp = std::env::temp_dir().join(format!("warden-base-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let touch = |p: std::path::PathBuf| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "").unwrap();
            p
        };

        // 文件不存在 → None(无配置不锚定)
        assert_eq!(
            config_base_dir(&tmp.join("nope").join("services.toml")),
            None
        );

        // `<base>/config/x.toml` → `<base>`(查找链布局:exe_dir / cwd / 平台位置)
        let f = touch(
            tmp.join("deploy")
                .join("warden")
                .join("config")
                .join(CONFIG_FILE_NAME),
        );
        assert_eq!(config_base_dir(&f), Some(tmp.join("deploy").join("warden")));

        // 平级文件($WARDEN_CONFIG 任意路径) → 文件所在目录
        let f = touch(tmp.join("anywhere").join("my.toml"));
        assert_eq!(config_base_dir(&f), Some(tmp.join("anywhere")));

        // 嵌套 config 只剥一层:`<x>/config/config/x.toml` → `<x>/config`
        let f = touch(
            tmp.join("x")
                .join("config")
                .join("config")
                .join(CONFIG_FILE_NAME),
        );
        assert_eq!(config_base_dir(&f), Some(tmp.join("x").join("config")));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn daemon_env_injects_and_service_overrides() {
        let toml = r#"
[daemon]
env = { LANG = "zh_CN", WARDEN = "1", OVERRIDE = "global" }

[[service]]
name = "a"
command = "/bin/true"
environment = { OVERRIDE = "service", OWN = "x" }
"#;
        let mut cfg = Config::parse(toml).unwrap();
        cfg.apply_daemon_env();
        let env = &cfg.services[0].environment;
        assert_eq!(
            env.get("LANG").map(String::as_str),
            Some("zh_CN"),
            "全局 env 应注入"
        );
        assert_eq!(env.get("WARDEN").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("OVERRIDE").map(String::as_str),
            Some("service"),
            "service 同名 key 覆盖全局"
        );
        assert_eq!(
            env.get("OWN").map(String::as_str),
            Some("x"),
            "service 自身 env 保留"
        );
        // 幂等:重复烘入不改变结果
        cfg.apply_daemon_env();
        assert_eq!(
            cfg.services[0]
                .environment
                .get("OVERRIDE")
                .map(String::as_str),
            Some("service")
        );
    }

    #[test]
    fn alert_webhook_default_none_and_parse() {
        let cfg = Config::parse("[[service]]\nname=\"a\"\ncommand=\"/bin/true\"\n").unwrap();
        assert!(cfg.daemon.alert_webhook.is_none());
        let cfg = Config::parse(
            "[daemon]\nalert_webhook=\"http://127.0.0.1:9/hook\"\n[[service]]\nname=\"a\"\ncommand=\"/bin/true\"\n",
        )
        .unwrap();
        assert_eq!(
            cfg.daemon.alert_webhook.as_deref(),
            Some("http://127.0.0.1:9/hook")
        );
    }

    #[test]
    fn parse_group_and_priority() {
        let toml = r#"
[[service]]
name = "a"
command = "/bin/true"
group = "core"
priority = 10
"#;
        let cfg = Config::parse(toml).unwrap();
        assert_eq!(cfg.services[0].group.as_deref(), Some("core"));
        assert_eq!(cfg.services[0].priority, 10);
    }

    #[test]
    fn default_group_and_priority() {
        let toml = "[[service]]\nname=\"a\"\ncommand=\"/bin/true\"\n";
        let cfg = Config::parse(toml).unwrap();
        assert_eq!(cfg.services[0].group, None, "group 缺省应为无分组");
        assert_eq!(cfg.services[0].priority, 0, "priority 缺省应为 0(最先启动)");
    }

    #[test]
    fn serialize_roundtrip_group_priority() {
        // runtime overlay(persist_runtime)直接序列化 ServiceConfig,
        // round-trip 不丢字段是 CRUD 重启恢复不丢配置的行为保障
        let toml = r#"
[[service]]
name = "a"
command = "/bin/true"
group = "edge"
priority = 7
ui_url = "http://127.0.0.1:8790"
config_file = "E:/rsiot-field/config.toml"
"#;
        let cfg = Config::parse(toml).unwrap();
        assert_eq!(
            cfg.services[0].config_file.as_deref(),
            Some("E:/rsiot-field/config.toml")
        );
        let s = toml::to_string(&cfg).unwrap();
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back.services[0].group.as_deref(), Some("edge"));
        assert_eq!(back.services[0].priority, 7);
        assert_eq!(
            back.services[0].ui_url.as_deref(),
            Some("http://127.0.0.1:8790")
        );
        assert_eq!(
            back.services[0].config_file.as_deref(),
            Some("E:/rsiot-field/config.toml")
        );
    }

    #[test]
    fn ui_url_and_config_file_default_none() {
        let toml = "[[service]]\nname=\"a\"\ncommand=\"/bin/true\"\n";
        let cfg = Config::parse(toml).unwrap();
        assert_eq!(cfg.services[0].ui_url, None);
        assert_eq!(
            cfg.services[0].config_file, None,
            "config_file 缺省应为 None"
        );
    }

    #[test]
    fn skips_group_with_path_separator() {
        // 组名用于组级 API 路径参数(/api/v1/groups/{group}/start),含 '/' 会破坏路由
        let toml = r#"
[[service]]
name = "a"
command = "/bin/true"
group = "web/ui"

[[service]]
name = "b"
command = "/bin/true"
group = "web"
"#;
        let cfg = Config::parse(toml).unwrap();
        assert_eq!(cfg.services.len(), 1, "含 '/' 的组名应整项跳过");
        assert_eq!(cfg.services[0].name, "b");
    }

    #[test]
    fn parse_proxy_section() {
        let toml = r#"
[proxy]
domain = "opc.dongx.site"
http_bind = "0.0.0.0:8080"
connect_timeout_ms = 3000
preserve_host = true

[[proxy.route]]
host = "fs2.opc.dongx.site"
to = "http://127.0.0.1:9000"
"#;
        let cfg = Config::parse(toml).unwrap();
        let p = cfg.proxy.expect("proxy 段存在");
        assert_eq!(p.domain.as_deref(), Some("opc.dongx.site"));
        assert_eq!(p.http_bind.as_deref(), Some("0.0.0.0:8080"));
        assert_eq!(p.https_bind, None);
        assert_eq!(p.connect_timeout_ms, 3000);
        assert!(p.preserve_host);
        assert_eq!(p.routes.len(), 1);
        let r = &p.routes[0];
        assert_eq!(r.host, "fs2.opc.dongx.site");
        assert_eq!(r.to.as_deref(), Some("http://127.0.0.1:9000"));
        assert_eq!(r.service, None);
        assert!(!r.preserve_host.unwrap_or(false));
    }

    #[test]
    fn default_proxy_absent() {
        let cfg = Config::parse("[daemon]\napi_bind = \"127.0.0.1:8789\"\n").unwrap();
        assert!(cfg.proxy.is_none(), "无 [proxy] 段 → None");
    }

    #[test]
    fn proxy_defaults_when_partial() {
        let toml = "[proxy]\ndomain = \"x.example.com\"\n";
        let cfg = Config::parse(toml).unwrap();
        let p = cfg.proxy.unwrap();
        assert_eq!(p.connect_timeout_ms, 5000, "缺省 5000");
        assert!(!p.preserve_host, "缺省 false");
        assert!(p.http_bind.is_none() && p.https_bind.is_none());
    }

    #[test]
    fn validate_proxy_rejects_to_and_service_both() {
        let toml = r#"
[proxy]
domain = "x.example.com"
http_bind = "0.0.0.0:8080"
[[proxy.route]]
host = "a.x.example.com"
to = "http://1"
service = "svc"
"#;
        let r = Config::parse(toml).unwrap();
        let errs = validate_config(&r);
        assert!(errs
            .iter()
            .any(|e| e.contains("to 与 service") && e.contains("二选一")));
    }

    #[test]
    fn validate_proxy_normalizes_host_lowercase() {
        let toml = r#"
[proxy]
domain = "x.example.com"
http_bind = "0.0.0.0:8080"
[[proxy.route]]
host = "A.X.Example.COM"
to = "http://1"
"#;
        let cfg = Config::parse(toml).unwrap();
        let cfg = normalize_config(cfg);
        assert_eq!(cfg.proxy.unwrap().routes[0].host, "a.x.example.com");
    }

    #[test]
    fn validate_proxy_rejects_wildcard_multilevel() {
        let toml = r#"
[proxy]
domain = "x.example.com"
http_bind = "0.0.0.0:8080"
[[proxy.route]]
host = "*.b.x.example.com"
to = "http://1"
"#;
        let r = Config::parse(toml).unwrap();
        let errs = validate_config(&r);
        assert!(errs.iter().any(|e| e.contains("仅支持单层")));
    }

    #[test]
    fn validate_proxy_rejects_duplicate_host() {
        let toml = r#"
[proxy]
domain = "x.example.com"
http_bind = "0.0.0.0:8080"
[[proxy.route]]
host = "a.x.example.com"
to = "http://1"
[[proxy.route]]
host = "a.x.example.com"
to = "http://2"
"#;
        let r = Config::parse(toml).unwrap();
        let errs = validate_config(&r);
        assert!(errs.iter().any(|e| e.contains("重复")));
    }

    #[test]
    fn validate_proxy_warns_when_both_binds_empty() {
        let toml = "[proxy]\ndomain = \"x.example.com\"\n";
        let r = Config::parse(toml).unwrap();
        let errs = validate_config(&r);
        assert!(errs.iter().any(|e| e.contains("无监听")));
    }

    #[test]
    fn validate_proxy_warns_service_not_found() {
        let toml = r#"
[proxy]
domain = "x.example.com"
http_bind = "0.0.0.0:8080"
[[proxy.route]]
host = "a.x.example.com"
service = "ghost"
"#;
        let r = Config::parse(toml).unwrap();
        let errs = validate_config_with_services(&r, &["other"]);
        assert!(errs
            .iter()
            .any(|e| e.contains("ghost") && e.contains("不存在")));
    }

    #[test]
    fn validate_proxy_warns_service_without_ui_url() {
        let toml = r#"
[proxy]
domain = "x.example.com"
http_bind = "0.0.0.0:8080"
[[service]]
name = "fs"
command = "/bin/true"
proxy = true
"#;
        let r = Config::parse(toml).unwrap();
        let errs = validate_config(&r);
        assert!(errs
            .iter()
            .any(|e| e.contains("fs") && e.contains("ui_url")));
    }

    #[test]
    fn validate_proxy_warns_invalid_subdomain_label() {
        let toml = r#"
[proxy]
domain = "x.example.com"
http_bind = "0.0.0.0:8080"
[[service]]
name = "fs"
command = "/bin/true"
proxy = true
ui_url = "http://127.0.0.1:8790"
subdomain = "fs-2"
"#;
        let r = Config::parse(toml).unwrap();
        let errs = validate_config(&r);
        assert!(errs
            .iter()
            .any(|e| e.contains("fs-2") && e.contains("[a-z0-9]+")));
    }

    #[test]
    fn validate_proxy_accepts_uppercase_subdomain_after_lowering() {
        // 标签校验按小写化后判断:FS2 → fs2 合法,不告警
        let toml = r#"
[proxy]
domain = "x.example.com"
http_bind = "0.0.0.0:8080"
[[service]]
name = "fs"
command = "/bin/true"
proxy = true
ui_url = "http://127.0.0.1:8790"
subdomain = "FS2"
"#;
        let r = Config::parse(toml).unwrap();
        let errs = validate_config(&r);
        assert!(!errs.iter().any(|e| e.contains("[a-z0-9]+")));
    }

    /// 意图:两个 proxy=true 服务的 auto 标签小写后相同(name="A" 缺省标签 a
    /// vs 显式 subdomain="a")→ 同一子域命中非确定(DashMap 迭代序),
    /// 必须告警而非静默。
    #[test]
    fn validate_proxy_warns_conflicting_auto_labels() {
        let toml = r#"
[proxy]
domain = "x.example.com"
http_bind = "0.0.0.0:8080"
[[service]]
name = "A"
command = "/bin/true"
proxy = true
ui_url = "http://127.0.0.1:1"
[[service]]
name = "other"
command = "/bin/true"
proxy = true
subdomain = "a"
ui_url = "http://127.0.0.1:2"
"#;
        let r = Config::parse(toml).unwrap();
        let errs = validate_config(&r);
        assert!(
            errs.iter()
                .any(|e| e.contains("标签") && e.contains("冲突")),
            "标签冲突应告警,实际:{errs:?}"
        );
        // 单服务合法配置不误报
        let toml = "[proxy]\ndomain = \"x.example.com\"\nhttp_bind = \"0.0.0.0:8080\"\n\
[[service]]\nname = \"fs\"\ncommand = \"/bin/true\"\nproxy = true\nui_url = \"http://127.0.0.1:1\"\n";
        let r = Config::parse(toml).unwrap();
        let errs = validate_config(&r);
        assert!(
            !errs.iter().any(|e| e.contains("冲突")),
            "单标签不应误报:{errs:?}"
        );
    }

    /// 意图:subdomain 小写化存储(校验层按小写判断,存储层须对齐)——
    /// P1 引擎把请求 Host 小写化后与标签比对,原样存大写会静默 miss → 421。
    #[test]
    fn normalize_lowercases_subdomain_storage() {
        let toml = r#"
[[service]]
name = "fs"
command = "/bin/true"
proxy = true
subdomain = "FS2"
"#;
        let cfg = Config::parse(toml).unwrap();
        assert_eq!(
            cfg.services[0].subdomain.as_deref(),
            Some("fs2"),
            "subdomain 须小写化存储"
        );
    }

    /// 意图:格式非法的 host(空串/裸 */含端口)永不匹配任何请求 Host
    /// (§4.3 小写+剥端口后比对),必须 warn 给用户反馈,不留静默脏路由。
    #[test]
    fn validate_proxy_warns_malformed_hosts() {
        let base = "[proxy]\ndomain = \"x.example.com\"\nhttp_bind = \"0.0.0.0:8080\"\n";
        for (host, expect) in [
            ("", "host 为空"),
            ("*", "'*.' 前缀"),
            ("a*.x.example.com", "'*.' 前缀"),
            ("a.x.example.com:8080", "禁端口"),
        ] {
            let toml = format!("{base}[[proxy.route]]\nhost = \"{host}\"\nto = \"http://1\"\n");
            let r = Config::parse(&toml).unwrap();
            let errs = validate_config(&r);
            assert!(
                errs.iter().any(|e| e.contains(expect)),
                "host '{host}' 应产生含 '{expect}' 的告警,实际:{errs:?}"
            );
        }
    }

    /// 意图:domain 空串/含 path/端口/通配符时 auto 路由整体不可用或产生
    /// 怪异剥后缀匹配,必须 warn。
    #[test]
    fn validate_proxy_warns_invalid_domain() {
        for domain in [
            "",
            "x.example.com:443",
            "a/b.example.com",
            "*.x.example.com",
        ] {
            let toml = format!("[proxy]\ndomain = \"{domain}\"\nhttp_bind = \"0.0.0.0:8080\"\n");
            let r = Config::parse(&toml).unwrap();
            let errs = validate_config(&r);
            assert!(
                errs.iter()
                    .any(|e| e.contains("domain") && e.contains("非法")),
                "domain '{domain}' 应告警非法,实际:{errs:?}"
            );
        }
    }

    // ── P2/P3:TLS 与证书检测配置 ─────────────────────────────────

    /// 意图:TLS 终止三件套(https_bind/cert_file/key_file)与 https 上游
    /// 自定义 CA 路径必须可解析透传。
    #[test]
    fn proxy_tls_fields_parse() {
        let toml = r#"
[proxy]
domain = "x.example.com"
http_bind = "0.0.0.0:8080"
https_bind = "0.0.0.0:8443"
cert_file = "/ssl/fullchain.pem"
key_file = "/ssl/privkey.pem"
upstream_ca_file = "/ssl/ca.pem"
"#;
        let p = Config::parse(toml).unwrap().proxy.unwrap();
        assert_eq!(p.https_bind.as_deref(), Some("0.0.0.0:8443"));
        assert_eq!(p.cert_file.as_deref(), Some("/ssl/fullchain.pem"));
        assert_eq!(p.key_file.as_deref(), Some("/ssl/privkey.pem"));
        assert_eq!(p.upstream_ca_file.as_deref(), Some("/ssl/ca.pem"));
    }

    /// 意图:[proxy.acme] 缺省时 expire_warn_days=21、renew_command=None;
    /// 编排器新字段(P6)缺省齐全(server=letsencrypt、renew_days=30),
    /// 显式配置时透传(P3 两形态:外部托管只检测 / warden 主动续期 + P6 编排)。
    #[test]
    fn proxy_acme_defaults_and_parse() {
        let p = Config::parse("[proxy]\nhttp_bind = \"0.0.0.0:8080\"\n")
            .unwrap()
            .proxy
            .unwrap();
        assert_eq!(p.acme.expire_warn_days, 21, "缺省告警阈值 21 天");
        assert!(p.acme.renew_command.is_none());
        assert!(p.acme.lego_path.is_none());
        assert!(p.acme.email.is_none());
        assert_eq!(p.acme.server, "letsencrypt", "缺省 ACME 目录");
        assert!(p.acme.dns_provider.is_none());
        assert!(p.acme.env_file.is_none());
        assert_eq!(p.acme.renew_days, 30, "缺省自动续期阈值 30 天");

        let p = Config::parse(
            "[proxy]\nhttp_bind = \"0.0.0.0:8080\"\n\
             [proxy.acme]\nexpire_warn_days = 14\nrenew_command = \"acme.sh -- renew\"\n\
             email = \"ops@example.com\"\ndns_provider = \"tencentcloud\"\n\
             server = \"letsencryptstaging\"\nenv_file = \"/etc/warden/acme.env\"\n\
             lego_path = \"/opt/lego\"\nrenew_days = 14\n",
        )
        .unwrap()
        .proxy
        .unwrap();
        assert_eq!(p.acme.expire_warn_days, 14);
        assert_eq!(p.acme.renew_command.as_deref(), Some("acme.sh -- renew"));
        assert_eq!(p.acme.lego_path.as_deref(), Some("/opt/lego"));
        assert_eq!(p.acme.email.as_deref(), Some("ops@example.com"));
        assert_eq!(p.acme.server, "letsencryptstaging");
        assert_eq!(p.acme.dns_provider.as_deref(), Some("tencentcloud"));
        assert_eq!(p.acme.env_file.as_deref(), Some("/etc/warden/acme.env"));
        assert_eq!(p.acme.renew_days, 14);
    }

    /// 意图:https_bind 已配但证书对缺失 → TLS 无法启动,必须 warn
    /// (运行时降级为 http 直转,用户需知情)。
    #[test]
    fn validate_proxy_warns_https_bind_without_cert() {
        let toml = "[proxy]\ndomain = \"x.example.com\"\nhttp_bind = \"0.0.0.0:8080\"\nhttps_bind = \"0.0.0.0:8443\"\n";
        let r = Config::parse(toml).unwrap();
        let errs = validate_config(&r);
        assert!(
            errs.iter()
                .any(|e| e.contains("https_bind") && e.contains("证书")),
            "https_bind 无证书对应有告警,实际:{errs:?}"
        );
    }

    /// 意图:证书对只配一半(cert 无 key / key 无 cert)→ 无法构建 acceptor,必须 warn。
    #[test]
    fn validate_proxy_warns_cert_key_pair_incomplete() {
        for (cert, key) in [
            (Some("/ssl/fullchain.pem"), None),
            (None, Some("/ssl/privkey.pem")),
        ] {
            let mut toml =
                String::from("[proxy]\ndomain = \"x.example.com\"\nhttp_bind = \"0.0.0.0:8080\"\n");
            if let Some(c) = cert {
                toml += &format!("cert_file = \"{c}\"\n");
            }
            if let Some(k) = key {
                toml += &format!("key_file = \"{k}\"\n");
            }
            let r = Config::parse(&toml).unwrap();
            let errs = validate_config(&r);
            assert!(
                errs.iter()
                    .any(|e| e.contains("cert_file") && e.contains("key_file")),
                "证书对不完整应有告警,实际:{errs:?}"
            );
        }
    }
}
