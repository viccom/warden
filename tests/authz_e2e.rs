//! e2e:token 角色——`[daemon] operator_token` 只有查看与启停既有服务的权限;
//! 增删改服务、服务配置文件读写、reload、反代/证书的写操作须全功能 `auth_token`
//! (方案与放行表见 docs/PLAN-API-AUTHZ.md)。
//!
//! **安全约束**:本文件的用例会触达写端点,`build_state` 一律显式传入临时目录内的
//! 配置路径,并在 fixture 里断言写回目标位于临时目录——传 `None` 时查找链最后一级是
//! `~/.config/warden/services.toml`(即生产配置)。

mod common;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt; // oneshot
use warden::api::{build_router, build_state, AppState};
use warden::config::Config;

/// 测试用 token(仅用于 e2e,不是任何真实凭据)。
const ADMIN: &str = "admin-token-for-e2e";
const OPERATOR: &str = "operator-token-for-e2e";

struct Fixture {
    state: AppState,
    cfg_path: PathBuf,
}

/// 临时目录 + 真实配置文件(一个 auto_start = false 的长期运行服务 `svc`)+ build_state。
/// `daemon_extra` 追加在 `[daemon]` 段(如 `operator_token = "…"`)。
fn setup(tag: &str, daemon_extra: &str) -> Fixture {
    setup_with_service(tag, daemon_extra, "svc")
}

/// 同 `setup`,但服务名可指定(路径百分号编码相关用例用中文名)。
fn setup_with_service(tag: &str, daemon_extra: &str, name: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("warden-authz-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("services.toml");
    let (cmd, args) = common::long_runner();
    std::fs::write(
        &cfg_path,
        format!(
            "[daemon]\ndata_dir = \"\"\nlog_dir = \"\"\nauth_token = \"{ADMIN}\"\n{daemon_extra}\n\n\
             [[service]]\nname = \"{name}\"\ncommand = \"{cmd}\"\nargs = {}\nauto_start = false\n",
            serde_json::to_string(&args).unwrap()
        ),
    )
    .unwrap();
    let cfg = Config::load(Some(&cfg_path)).unwrap();
    let state = build_state(cfg, Some(cfg_path.clone()));
    // 写回目标必须是临时目录里的配置文件(防 e2e 误写生产配置)
    assert!(
        state.effective_config_path().starts_with(&dir),
        "e2e 写回目标不在临时目录:{}",
        state.effective_config_path().display()
    );
    Fixture { state, cfg_path }
}

/// 发请求;`auth` 为 `Authorization` 头的完整值(`Bearer …`)。
async fn hit(
    state: &AppState,
    method: &str,
    uri: &str,
    auth: Option<&str>,
    body: Option<serde_json::Value>,
) -> (StatusCode, String) {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(a) = auth {
        b = b.header("authorization", a);
    }
    let req = match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = build_router(state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn get(state: &AppState, uri: &str, auth: &str) -> (StatusCode, String) {
    hit(state, "GET", uri, Some(auth), None).await
}

async fn post(state: &AppState, uri: &str, auth: &str) -> (StatusCode, String) {
    hit(state, "POST", uri, Some(auth), None).await
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

/// 一条"应当被拒"的请求:方法、URI、可选 JSON body。
type DenyCase = (&'static str, String, Option<serde_json::Value>);

/// 操作权限必须被拒的请求矩阵:服务增删改、配置读写、reload + 反代/证书写操作。
fn denied_cases() -> Vec<DenyCase> {
    let cases = vec![
        (
            "POST",
            "/api/v1/services".into(),
            Some(serde_json::json!({ "name": "evil", "command": "whatever" })),
        ),
        (
            "PUT",
            "/api/v1/services/svc".into(),
            Some(serde_json::json!({ "name": "svc", "command": "whatever" })),
        ),
        ("DELETE", "/api/v1/services/svc".into(), None),
        ("GET", "/api/v1/services/svc/config".into(), None),
        ("GET", "/api/v1/services/svc/config-file".into(), None),
        (
            "PUT",
            "/api/v1/services/svc/config-file".into(),
            Some(serde_json::json!({ "content": "x" })),
        ),
        ("POST", "/api/v1/config/reload".into(), None),
    ];
    cases.into_iter().chain(proxy_write_cases()).collect()
}

/// 反代/证书的写操作(reverse-proxy feature 未编译时没有这些路由)。
#[cfg(feature = "reverse-proxy")]
fn proxy_write_cases() -> Vec<DenyCase> {
    /// 带路由 body 的写操作(create / update)。
    fn route(method: &'static str, uri: &str) -> DenyCase {
        (
            method,
            uri.to_string(),
            Some(serde_json::json!({ "host": "a.example", "to": "http://127.0.0.1:1" })),
        )
    }
    vec![
        route("POST", "/api/v1/proxy/routes"),
        route("PUT", "/api/v1/proxy/routes/a.example"),
        ("DELETE", "/api/v1/proxy/routes/a.example".into(), None),
        ("PUT", "/api/v1/proxy/cert/acme".into(), None),
        ("POST", "/api/v1/proxy/cert/issue".into(), None),
        ("POST", "/api/v1/proxy/cert/renew".into(), None),
        ("POST", "/api/v1/proxy/cert/lego/install".into(), None),
    ]
}

#[cfg(not(feature = "reverse-proxy"))]
fn proxy_write_cases() -> Vec<DenyCase> {
    Vec::new()
}

/// 轮询到服务 Running(启动有就绪推进,立即 stop 可能撞上 Starting)。
async fn wait_running(state: &AppState, name: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (status, body) = get(state, &format!("/api/v1/services/{name}"), &bearer(ADMIN)).await;
        if status == StatusCode::OK && body.contains("\"running\"") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "服务 {name} 未在 5s 内进入 running:{body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 操作权限:放行表内的只读与启停端点全部可用。
#[tokio::test]
async fn operator_token_can_read_and_control_existing_services() {
    let f = setup("allow", &format!("operator_token = \"{OPERATOR}\""));
    let op = bearer(OPERATOR);
    let base = "/api/v1/services";

    for uri in [
        base,
        &format!("{base}/svc"),
        &format!("{base}/svc/metrics"),
        &format!("{base}/svc/logs"),
    ] {
        let (status, body) = get(&f.state, uri, &op).await;
        assert_eq!(status, StatusCode::OK, "{uri}:{body}");
    }

    let (status, body) = post(&f.state, &format!("{base}/svc/start"), &op).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_running(&f.state, "svc").await;
    let (status, body) = post(&f.state, &format!("{base}/svc/restart"), &op).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_running(&f.state, "svc").await;
    let (status, body) = post(&f.state, &format!("{base}/svc/stop"), &op).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // 批量与组级启停
    for uri in [
        format!("{base}/start-all"),
        format!("{base}/stop-all"),
        "/api/v1/groups/any/start".to_string(),
        "/api/v1/groups/any/stop".to_string(),
    ] {
        let (status, body) = post(&f.state, &uri, &op).await;
        assert_eq!(status, StatusCode::OK, "{uri}:{body}");
    }

    // 反代只读面板(feature 未编译时无此路由)
    #[cfg(feature = "reverse-proxy")]
    {
        let (status, body) = get(&f.state, "/api/v1/proxy", &op).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let _ = std::fs::remove_dir_all(f.cfg_path.parent().unwrap());
}

/// 意图:UI 用 encodeURIComponent 发送名称;中文服务名经百分号编码后,操作权限
/// 同样可查看状态/日志并启停(路径参数先解码再匹配,不再一刀切拒绝 `%`)。
#[tokio::test]
async fn operator_token_can_control_percent_encoded_service_name() {
    let f = setup_with_service(
        "encoded",
        &format!("operator_token = \"{OPERATOR}\""),
        "svc-中文",
    );
    let op = bearer(OPERATOR);
    // "svc-中文" 的 URL 编码(中 = %E4%B8%AD,文 = %E6%96%87)
    let enc_name = "svc-%E4%B8%AD%E6%96%87";

    let (status, body) = get(&f.state, &format!("/api/v1/services/{enc_name}"), &op).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = post(&f.state, &format!("/api/v1/services/{enc_name}/start"), &op).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_running(&f.state, enc_name).await;
    let (status, body) = get(&f.state, &format!("/api/v1/services/{enc_name}/logs"), &op).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = post(&f.state, &format!("/api/v1/services/{enc_name}/stop"), &op).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let _ = std::fs::remove_dir_all(f.cfg_path.parent().unwrap());
}

/// 操作权限:放行表外的端点一律 403(JSON,body 含 forbidden),配置文件字节不变。
#[tokio::test]
async fn operator_token_cannot_define_modify_or_delete_services() {
    let f = setup("deny", &format!("operator_token = \"{OPERATOR}\""));
    let op = bearer(OPERATOR);
    let before = std::fs::read_to_string(&f.cfg_path).unwrap();

    let denied = denied_cases();
    for (method, uri, body) in &denied {
        let (status, resp) = hit(&f.state, method, uri, Some(&op), body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}:{resp}");
        assert!(
            resp.contains("forbidden"),
            "{method} {uri}:403 须为 JSON:{resp}"
        );
    }

    assert_eq!(
        std::fs::read_to_string(&f.cfg_path).unwrap(),
        before,
        "被拒请求不得改动配置文件"
    );
    let _ = std::fs::remove_dir_all(f.cfg_path.parent().unwrap());
}

/// 配了操作权限 token 后,全功能 token 的行为不变。
#[tokio::test]
async fn admin_token_keeps_full_access_when_operator_is_configured() {
    let f = setup("admin", &format!("operator_token = \"{OPERATOR}\""));
    let admin = bearer(ADMIN);

    let (status, body) = hit(
        &f.state,
        "POST",
        "/api/v1/services",
        Some(&admin),
        Some(serde_json::json!({ "name": "added", "command": "whatever", "auto_start": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = get(&f.state, "/api/v1/services/svc/config", &admin).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = hit(
        &f.state,
        "DELETE",
        "/api/v1/services/added",
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let _ = std::fs::remove_dir_all(f.cfg_path.parent().unwrap());
}

/// 未配置 operator_token:除 auth_token 外的任何 Bearer 都是 401(与旧版行为一致)。
#[tokio::test]
async fn without_operator_token_any_other_bearer_is_unauthorized() {
    let f = setup("legacy", "");
    let (status, body) = get(&f.state, "/api/v1/services", &bearer(OPERATOR)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    // 401 仍是纯文本(既有契约)
    assert_eq!(body, "invalid or missing token");
    let (status, _) = post(&f.state, "/api/v1/services/svc/start", &bearer(OPERATOR)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let _ = std::fs::remove_dir_all(f.cfg_path.parent().unwrap());
}

/// 意图:空 operator_token 等同未配置——`Authorization: Bearer `(空值)不得获得任何角色。
#[tokio::test]
async fn empty_operator_token_is_treated_as_unconfigured() {
    let f = setup("empty", "operator_token = \"\"");
    for (method, uri) in [
        ("GET", "/api/v1/services"),
        ("POST", "/api/v1/services/svc/stop"),
    ] {
        let (status, body) = hit(&f.state, method, uri, Some("Bearer "), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}:{body}");
    }
    let _ = std::fs::remove_dir_all(f.cfg_path.parent().unwrap());
}

/// 意图:operator_token 与 auth_token 相同时按全功能处理(不得因配置疏忽把管理员降权)。
#[tokio::test]
async fn operator_token_equal_to_admin_token_acts_as_admin() {
    let f = setup("same", &format!("operator_token = \"{ADMIN}\""));
    let (status, body) = hit(
        &f.state,
        "POST",
        "/api/v1/services",
        Some(&bearer(ADMIN)),
        Some(serde_json::json!({ "name": "added", "command": "whatever", "auto_start": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let _ = std::fs::remove_dir_all(f.cfg_path.parent().unwrap());
}
