//! 静态 token 鉴权中间件 + token 角色。
//!
//! `[daemon]` 两种 token:
//! - `auth_token`:全功能。
//! - `operator_token`(可选):操作权限——只读 + 启停既有服务;其余端点须全功能 token
//!   (放行表见 `operator_allowed`,显式列举、默认拒绝)。未配置时行为与只有
//!   `auth_token` 时完全一致。
//!
//! 角色判定与放行判定都是纯函数(无 IO),内联单测覆盖全部分支。

use axum::body::Body;
use axum::extract::State;
use axum::http::{header::HeaderMap, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::api::AppState;
use crate::error::WardenError;

/// token 角色。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    /// 全功能(`auth_token`)。
    Admin,
    /// 操作权限(`operator_token`):只读 + 启停既有服务。
    Operator,
}

/// 已配置 token 对应的角色(全功能优先);不匹配任何已配置 token → None。
/// 空串 token 视为未配置——否则 `Authorization: Bearer `(空值)即可匹配出角色。
fn resolve_role(st: &AppState, presented: &str) -> Option<Role> {
    if configured_token(&st.auth_token) == Some(presented) {
        Some(Role::Admin)
    } else if configured_token(&st.operator_token) == Some(presented) {
        Some(Role::Operator)
    } else {
        None
    }
}

/// 已配置(非空)的 token 值。
fn configured_token(token: &Option<String>) -> Option<&str> {
    token.as_deref().filter(|t| !t.is_empty())
}

/// 解码路径段里的 `%XX`(UTF-8 字节序列);非法转义或结果非 UTF-8 返回 None。
fn percent_decode(s: &str) -> Option<String> {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex(*bytes.get(i + 1)?)?;
            let lo = hex(*bytes.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 操作权限(Operator)的放行判定(纯函数,无 IO)。**显式放行,默认拒绝**:
/// - `GET`/`HEAD`:服务列表 / 状态 / metrics / 日志(含 SSE)、反代状态、证书状态面板
/// - `POST`:单服务 start / stop / restart、start-all / stop-all、组启停
///
/// 其余一律拒绝:服务的增删改、`get_config`(含 environment 明文)、`config-file`、
/// `config/reload`、反代与证书的写操作,以及以后新增的任何端点——新端点须在此登记
/// 并补单测矩阵,才对操作权限开放。
///
/// 路径按原始分段匹配;路径参数段先做一次百分号解码(支持中文/空格等
/// `encodeURIComponent` 名称),解码后为空、为 `.`/`..`、含 `/`/`\`/NUL/控制字符
/// 或转义非法则拒绝——防止编码分隔符/点段与路由器的解码语义产生歧义。
fn operator_allowed(method: &Method, path: &str) -> Result<(), &'static str> {
    /// 路径参数段:可解码且解码结果不含路径歧义字符。
    fn param(s: &str) -> bool {
        let Some(decoded) = percent_decode(s) else {
            return false;
        };
        !decoded.is_empty()
            && decoded != "."
            && decoded != ".."
            && !decoded.contains(['/', '\\', '\0'])
            && !decoded.chars().any(char::is_control)
    }

    let mut segments = path.split('/');
    if segments.next() != Some("") {
        return Err("路径不以 / 开头");
    }
    let segments: Vec<&str> = segments.collect();
    if segments.iter().any(|s| s.is_empty()) {
        return Err("路径含空段");
    }
    match (method.as_str(), segments.as_slice()) {
        // 只读:服务列表 / 状态 / metrics / 日志(含 SSE)
        ("GET" | "HEAD", ["api", "v1", "services"]) => {}
        ("GET" | "HEAD", ["api", "v1", "services", name]) if param(name) => {}
        ("GET" | "HEAD", ["api", "v1", "services", name, "metrics"]) if param(name) => {}
        ("GET" | "HEAD", ["api", "v1", "services", name, "logs"]) if param(name) => {}
        ("GET" | "HEAD", ["api", "v1", "services", name, "logs", "stream"]) if param(name) => {}
        // 启停:单服务 / 批量 / 组级
        ("POST", ["api", "v1", "services", name, "start" | "stop" | "restart"]) if param(name) => {}
        ("POST", ["api", "v1", "services", "start-all" | "stop-all"]) => {}
        ("POST", ["api", "v1", "groups", group, "start" | "stop"]) if param(group) => {}
        // 只读:反代状态 / 证书状态面板
        ("GET" | "HEAD", ["api", "v1", "proxy"]) => {}
        ("GET" | "HEAD", ["api", "v1", "proxy", "cert"]) => {}
        _ => return Err("该接口需要全功能 token(auth_token)"),
    }
    Ok(())
}

/// 角色权限:全功能不受限;操作权限查放行表。
fn check_role(role: Role, method: &Method, path: &str) -> Result<(), &'static str> {
    match role {
        Role::Admin => Ok(()),
        Role::Operator => operator_allowed(method, path),
    }
}

/// 取 `Authorization: Bearer <token>` 中的 token(无该头或非 Bearer → None)。
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()
        .map(|h| h.strip_prefix("Bearer ").unwrap_or(""))
}

/// 校验 `Authorization: Bearer <token>` 并按角色判定权限。
/// - 未配置 token(空) → 全部放行
/// - `/` 与 `/api/v1/health` 放行(UI 页面与探活)
/// - token 无效或缺失 → `401`(纯文本,既有契约)
/// - 操作权限 token 访问放行表之外的端点 → `403`(JSON,`WardenError::Forbidden`)
pub async fn auth_middleware(
    State(st): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    // 未配置 token → 不鉴权
    if st.auth_token.is_none() {
        return next.run(req).await;
    }
    // 白名单:UI 页面 + 健康端点(浏览器直接打开 / 与探活,无需 token)
    let path = req.uri().path();
    if path == "/" || path == "/api/v1/health" {
        return next.run(req).await;
    }
    let presented = bearer_token(req.headers()).unwrap_or("");
    // 判定阶段只借用 req;放行时才移交所有权
    let Some(role) = resolve_role(&st, presented) else {
        // INFO 级落日志:桌面版 WebView 会话/多节点配错 token 时,现场可从
        // 日志直接定位(401 在 UI 只表现为"无权限/保存失败",无详情)
        tracing::info!("[auth] 拒绝 {} {}(token 无效或缺失)", req.method(), path);
        return (StatusCode::UNAUTHORIZED, "invalid or missing token").into_response();
    };
    if let Err(why) = check_role(role, req.method(), path) {
        tracing::info!(
            "[auth] 操作权限 token 被拒绝 {} {}({why})",
            req.method(),
            path
        );
        return WardenError::Forbidden(format!(
            "操作权限 token 不能执行此操作(仅支持查看状态/日志与启停既有服务):{} {}",
            req.method(),
            path
        ))
        .into_response();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    /// 用 TOML 建 AppState;配置路径指向临时目录下的不存在文件(不走查找链——
    /// 传 None 时最后一级是 ~/.config/warden/services.toml)。本模块单测不触达写端点。
    fn state(daemon: &str) -> AppState {
        let cfg = Config::parse(&format!("[daemon]\n{daemon}")).unwrap();
        let cfg_path = std::env::temp_dir()
            .join(format!("warden-authz-unit-{}", std::process::id()))
            .join("services.toml");
        crate::api::build_state(cfg, Some(cfg_path))
    }

    fn method(m: &str) -> Method {
        Method::from_bytes(m.as_bytes()).unwrap()
    }

    const TWO_TOKENS: &str =
        "data_dir = \"\"\nlog_dir = \"\"\nauth_token = \"admin\"\noperator_token = \"oper\"\n";

    #[test]
    fn resolve_role_maps_tokens_and_rejects_unknown() {
        let st = state(TWO_TOKENS);
        assert_eq!(resolve_role(&st, "admin"), Some(Role::Admin));
        assert_eq!(resolve_role(&st, "oper"), Some(Role::Operator));
        assert_eq!(resolve_role(&st, "other"), None);
        assert_eq!(resolve_role(&st, ""), None);
    }

    /// 意图:空 operator_token 等同未配置——空值不得匹配出任何角色。
    #[test]
    fn resolve_role_treats_empty_operator_token_as_unconfigured() {
        let st = state(
            "data_dir = \"\"\nlog_dir = \"\"\nauth_token = \"admin\"\noperator_token = \"\"\n",
        );
        assert_eq!(resolve_role(&st, ""), None);
        assert_eq!(resolve_role(&st, "admin"), Some(Role::Admin));
    }

    /// 意图:两个 token 配成相同时按全功能(不得因配置疏忽把管理员降权)。
    #[test]
    fn resolve_role_prefers_admin_when_tokens_are_equal() {
        let st = state(
            "data_dir = \"\"\nlog_dir = \"\"\nauth_token = \"same\"\noperator_token = \"same\"\n",
        );
        assert_eq!(resolve_role(&st, "same"), Some(Role::Admin));
    }

    /// 意图:放行表 = 只读(服务 / 反代 / 证书面板)+ 启停;每条都显式列出。
    #[test]
    fn operator_allowed_accepts_only_read_and_start_stop_routes() {
        let cases = [
            ("GET", "/api/v1/services"),
            ("HEAD", "/api/v1/services"),
            ("GET", "/api/v1/services/svc"),
            ("GET", "/api/v1/services/svc/metrics"),
            ("GET", "/api/v1/services/svc/logs"),
            ("GET", "/api/v1/services/svc/logs/stream"),
            ("POST", "/api/v1/services/svc/start"),
            ("POST", "/api/v1/services/svc/stop"),
            ("POST", "/api/v1/services/svc/restart"),
            ("POST", "/api/v1/services/start-all"),
            ("POST", "/api/v1/services/stop-all"),
            ("POST", "/api/v1/groups/core/start"),
            ("POST", "/api/v1/groups/core/stop"),
            ("GET", "/api/v1/proxy"),
            ("GET", "/api/v1/proxy/cert"),
        ];
        for (m, p) in cases {
            assert_eq!(operator_allowed(&method(m), p), Ok(()), "{m} {p} 应放行");
        }
    }

    /// 意图:放行表之外一律拒绝——全部 PUT/DELETE/PATCH、新增服务、`get_config`、
    /// `config-file`、reload、反代/证书写操作、以后新增的端点、方法不符、路径段不规整。
    #[test]
    fn operator_allowed_denies_everything_else_by_default() {
        let cases = [
            ("POST", "/api/v1/services"),
            ("PUT", "/api/v1/services/svc"),
            ("DELETE", "/api/v1/services/svc"),
            ("PATCH", "/api/v1/services/svc"),
            ("GET", "/api/v1/services/svc/config"),
            ("GET", "/api/v1/services/svc/config-file"),
            ("PUT", "/api/v1/services/svc/config-file"),
            ("POST", "/api/v1/config/reload"),
            ("POST", "/api/v1/proxy/routes"),
            ("PUT", "/api/v1/proxy/routes/a.example"),
            ("DELETE", "/api/v1/proxy/routes/a.example"),
            ("PUT", "/api/v1/proxy/cert/acme"),
            ("POST", "/api/v1/proxy/cert/issue"),
            ("GET", "/api/v1/proxy/cert/lego/install"),
            ("GET", "/api/v1/audit"),
            ("GET", "/api/v1/services/svc/archive"),
            ("POST", "/api/v1/services/svc/restart-all"),
            // 方法不符:只读端点不可写,启停端点不可读
            ("GET", "/api/v1/services/svc/start"),
            ("POST", "/api/v1/proxy"),
            // 路径段不规整:末尾斜杠、空段、不以 / 开头、编码后的分隔符
            ("GET", "/api/v1/services/"),
            ("GET", "/api/v1/services//svc"),
            ("GET", "api/v1/services"),
            ("GET", "/api/v1/services/svc%2Fconfig"),
            ("POST", "/api/v1/services/svc%2Fstop"),
            ("POST", "/api/v1/groups/a%2Fb/start"),
        ];
        for (m, p) in cases {
            assert!(operator_allowed(&method(m), p).is_err(), "{m} {p} 不应放行");
        }
    }

    /// 意图:路径参数允许常见的 URL 编码名称(中文/空格等,UI 用 encodeURIComponent 发送),
    /// 但解码后的分隔符、点段、控制字符与非法转义一律拒绝。
    #[test]
    fn operator_allowed_handles_percent_encoded_names() {
        let allowed_cases = [
            ("GET", "/api/v1/services/%E4%B8%AD%E6%96%87"),
            ("POST", "/api/v1/services/%E4%B8%AD%E6%96%87/restart"),
            ("GET", "/api/v1/services/svc%20a/logs/stream"),
            ("POST", "/api/v1/groups/%E7%BB%84/start"),
            ("GET", "/api/v1/services/svc%25x"),
        ];
        for (m, p) in allowed_cases {
            assert_eq!(operator_allowed(&method(m), p), Ok(()), "{m} {p} 应放行");
        }
        let denied_cases = [
            ("GET", "/api/v1/services/."),
            ("GET", "/api/v1/services/.."),
            ("GET", "/api/v1/services/%2e%2e"),
            ("GET", "/api/v1/services/svc%2Fconfig"),
            ("GET", "/api/v1/services/svc%5Cx"),
            ("GET", "/api/v1/services/%00"),
            ("GET", "/api/v1/services/%E4%B8"),
            ("GET", "/api/v1/services/%ZZ"),
            ("GET", "/api/v1/services/%E4"),
            ("GET", "/api/v1/services/a%0Ab"),
        ];
        for (m, p) in denied_cases {
            assert!(operator_allowed(&method(m), p).is_err(), "{m} {p} 不应放行");
        }
    }
}
