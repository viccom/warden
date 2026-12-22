//! e2e:命令路径白名单(`[daemon] allowed_command_paths`)。
//!
//! 只约束经 API 新增服务、或修改服务时更换 `command`;配置文件中的既有定义不受影响。
//!
//! **安全约束**:本文件的用例会触达写端点,`build_state` 一律显式传入临时目录内的
//! 配置路径,并在 fixture 里断言写回目标位于临时目录——传 `None` 时查找链最后一级是
//! `~/.config/warden/services.toml`(即生产配置)。

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt; // oneshot
use warden::api::{build_router, build_state, AppState};
use warden::config::Config;

struct Fixture {
    state: AppState,
    cfg_path: PathBuf,
}

/// 临时目录 + 真实配置文件 + build_state;`extra_daemon` 追加在 `[daemon]` 段。
fn setup(tag: &str, extra_daemon: &str, services: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("warden-cmdpath-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("services.toml");
    std::fs::write(
        &cfg_path,
        format!("[daemon]\ndata_dir = \"\"\nlog_dir = \"\"\n{extra_daemon}\n{services}"),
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

/// 测试用绝对路径(跨平台;Windows 上 `/x` 不是绝对路径;统一成正斜杠,
/// TOML 基本字符串里无需转义)。
fn abs(parts: &[&str]) -> String {
    let mut p = std::env::temp_dir();
    for x in parts {
        p.push(x);
    }
    p.to_string_lossy().replace('\\', "/")
}

/// 最小服务 body(其余字段走 serde 缺省)。
fn service(name: &str, command: &str) -> serde_json::Value {
    serde_json::json!({ "name": name, "command": command, "auto_start": false })
}

async fn hit(
    state: &AppState,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, String) {
    let b = Request::builder().method(method).uri(uri);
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

fn allowlist(paths: &[String]) -> String {
    let items: Vec<String> = paths.iter().map(|p| format!("\"{p}\"")).collect();
    format!("allowed_command_paths = [{}]", items.join(", "))
}

/// 取错误响应 JSON 的 message 并归一斜杠方向:JSON 会再转义一层 `\\`,
/// 且错误文案里的路径由 Path::display() 按平台分隔符输出(Windows 为 `\`)。
fn message_slashes(body: &str) -> String {
    let msg = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.get("message")
                .and_then(|m| m.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.to_string());
    msg.replace('\\', "/")
}

/// 缺省不限制:经 API 可以登记任意命令(与旧版行为一致)。
#[tokio::test]
async fn allowlist_off_by_default_lets_api_register_any_command() {
    let f = setup("off", "", "");
    let (status, body) = hit(
        &f.state,
        "POST",
        "/api/v1/services",
        Some(service("bare", "some-bare-command")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let _ = std::fs::remove_dir_all(f.cfg_path.parent().unwrap());
}

/// 受限时:白名单外 / 非绝对路径的命令被拒,原因给出命令、允许项与放行办法;
/// 配置文件不被改动。
#[tokio::test]
async fn allowlist_rejects_disallowed_command_with_detailed_reason() {
    let allowed = abs(&["opt", "app"]);
    let f = setup("reject", &allowlist(std::slice::from_ref(&allowed)), "");
    let before = std::fs::read_to_string(&f.cfg_path).unwrap();

    let outside = abs(&["opt", "other", "x"]);
    let (status, body) = hit(
        &f.state,
        "POST",
        "/api/v1/services",
        Some(service("outside", &outside)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let msg = message_slashes(&body);
    assert!(msg.contains("命令路径受限"), "{msg}");
    assert!(msg.contains(&outside), "原因须给出被检查的命令:{msg}");
    assert!(msg.contains(&allowed), "原因须列出当前允许项:{msg}");

    let (status, body) = hit(
        &f.state,
        "POST",
        "/api/v1/services",
        Some(service("bare", "socat")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("绝对路径"), "{body}");

    assert_eq!(std::fs::read_to_string(&f.cfg_path).unwrap(), before);
    let _ = std::fs::remove_dir_all(f.cfg_path.parent().unwrap());
}

/// 受限时:允许目录下的命令照常登记。
#[tokio::test]
async fn allowlist_accepts_command_under_allowed_root() {
    let allowed = abs(&["opt", "app"]);
    let f = setup("accept", &allowlist(std::slice::from_ref(&allowed)), "");
    let cmd = abs(&["opt", "app", "bin", "x"]);
    let (status, body) = hit(
        &f.state,
        "POST",
        "/api/v1/services",
        Some(service("inside", &cmd)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let _ = std::fs::remove_dir_all(f.cfg_path.parent().unwrap());
}

/// 意图:存量服务(命令不在白名单内)启动时照常加载;经 API 修改但没换 `command` 时放行,
/// 换成白名单外的命令才拒绝。
#[tokio::test]
async fn update_allows_unchanged_command_but_blocks_switching_to_disallowed() {
    let allowed = abs(&["opt", "app"]);
    let legacy_cmd = abs(&["elsewhere", "legacy"]);
    let services =
        format!("[[service]]\nname = \"legacy\"\ncommand = \"{legacy_cmd}\"\nauto_start = false\n");
    let f = setup(
        "update",
        &allowlist(std::slice::from_ref(&allowed)),
        &services,
    );

    // 存量定义不受白名单影响:服务已加载
    let (status, body) = hit(&f.state, "GET", "/api/v1/services", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("\"legacy\""), "{body}");

    // 未换 command:放行
    let (status, body) = hit(
        &f.state,
        "PUT",
        "/api/v1/services/legacy",
        Some(service("legacy", &legacy_cmd)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // 换成白名单外的命令:拒绝
    let (status, body) = hit(
        &f.state,
        "PUT",
        "/api/v1/services/legacy",
        Some(service("legacy", &abs(&["opt", "other", "y"]))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("命令路径受限"), "{body}");
    let _ = std::fs::remove_dir_all(f.cfg_path.parent().unwrap());
}

/// 意图:允许项全部无效时不得退化为「不限制」。
#[tokio::test]
async fn allowlist_with_only_invalid_entries_rejects_everything() {
    let f = setup(
        "invalid",
        "allowed_command_paths = [\"relative\", \"\"]",
        "",
    );
    let (status, body) = hit(
        &f.state,
        "POST",
        "/api/v1/services",
        Some(service("x", &abs(&["opt", "app", "x"]))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("没有一项是合法"), "{body}");
    let _ = std::fs::remove_dir_all(f.cfg_path.parent().unwrap());
}
