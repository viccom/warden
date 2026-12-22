# 实施方案:API 鉴权角色(操作权限 token)+ 命令路径白名单

> **状态**:**已实施完成(2026-12-22)**,双形态 fmt/clippy/test 全绿(默认 268 / 无默认 189 passed);当日深度审查发现的问题已逐项修复(见文末「深度审查修复」),与三个功能提交一并推送。checkbox 记录 TDD 过程;偏差与教训见文末「实施记录」。
> **日期**:2026-12-22
> **验证门槛**(CLAUDE.md):每步 `cargo fmt --all --check` + `cargo clippy --all-targets --jobs 6 -- -D warnings` + `cargo test --jobs 6` 三项全绿,默认 feature 与 `--no-default-features` 两形态;改到发行包内容另跑 `./scripts/package-cli-dist.sh --bin-dir target/release --platform linux-x86_64 --out /tmp/pkg`。

---

## 背景

warden 的 HTTP API 等价于「进程定义 + 进程启停」:拿到有效 token 的人可以

- 新增服务(`POST /api/v1/services`)以 warden 运行身份执行任意程序;
- 修改既有服务的 `command` / `args` / `environment` 后 restart;
- 经 `config-file` 端点读写 warden 账号可访问的任意文件;
- 读取各服务 `environment` 里的下游凭据(`GET /services/{name}/config` 明文)。

而鉴权此前只有「有 / 无 token」一个开关,`auth_token` 一旦共享即等于交出 warden 运行账号。
进程监护器的 API 天然是代码执行接口,靠输入校验(命令白名单、参数过滤)无法做成安全边界——
解释器(`python3 -c`、`node -e`)与环境变量(`LD_PRELOAD`、`PATH`)总能绕过。因此加固落在两处:

1. **谁有权「定义」服务**——共享出去的 token 只保留「查看 + 启停既有服务」;
2. **API 新增程序先过路径检查**——作为防误操作的第二道围栏(不是安全边界)。

## 目标

- 默认行为与旧版逐字节一致:不配新字段 = 不启用;旧配置无需修改;旧二进制忽略新字段(回滚安全)。
- `[daemon] operator_token`:操作权限(只读 + 启停既有服务),不能新增/修改/删除。
- `[daemon] allowed_command_paths`:非空时,经 API 新增服务、或修改服务时更换 `command`,命令须位于允许路径之下;不通过给出详细原因。

## 范围外(本期不做)

- 多用户 / 多 token、细粒度 scopes、token 撤销列表;token 存哈希。
- 常数时间比较(已知限制,单独小改动处理)。
- `working_dir` / `config_file` 的路径白名单;`args` / `environment` 的约束。
- Web UI 按角色隐藏按钮(操作权限点编辑/保存会看到 `HTTP 403`,文档写明)。
- 审计中的真实来源 IP(请求经反代时 warden 只看到回环地址;来源 IP 以外层 nginx access log 为准)。
- warden 运行身份隔离(专用服务账号,另行立项)。

## 设计

### 配置 schema(`[daemon]`,遵循 CLAUDE.md「新增配置字段」约定:`#[serde(default)]` + 手写 `Default`)

```toml
[daemon]
auth_token     = "…"                                # 全功能 token(语义不变)
# operator_token = "…"                              # 操作权限 token;缺省无 = 不启用
# allowed_command_paths = ["/home/ncpe/.local/bin"] # 命令路径白名单;缺省空 = 不限制
```

### 操作权限(operator)的放行表 —— 显式列举,默认拒绝

| 类别 | 端点 |
|---|---|
| 只读 | `GET /api/v1/services`、`GET /api/v1/services/{name}`、`/metrics`、`/logs`、`/logs/stream`、`GET /api/v1/proxy`、`GET /api/v1/proxy/cert` |
| 启停 | `POST /api/v1/services/{name}/start\|stop\|restart`、`POST /api/v1/services/start-all\|stop-all`、`POST /api/v1/groups/{group}/start\|stop` |
| 须全功能 | 其余全部:服务的增删改、`get_config`(含 `environment` 明文)、`config-file` 读写、`config/reload`、反代路由与证书的写操作,以及**以后新增的任何端点** |

- 判定集中在 `auth_middleware`,用纯函数 `operator_allowed(method, path)`;各 handler 不动。
- 路径按原始分段匹配;路径参数段先做一次百分号解码(支持中文/空格等 `encodeURIComponent` 名称,与 UI 发送方式一致),解码后为空、为 `.`/`..`、含 `/`/`\`/NUL/控制字符或转义非法一律拒绝(防编码分隔符/点段与路由器解码语义产生歧义)。
- `HEAD` 与 `GET` 同等对待。

### 命令路径白名单

- 启用条件:**原始列表非空**。列表中不是规范化绝对路径的项无效并告警;**有效项为 0 时一律拒绝**(宁可拒绝,不可静默放开)。
- 匹配按路径分量(`Path::components()`):命令须等于某允许项或位于其目录之下;拒绝含 `..` 的命令;Windows 不区分大小写,其余平台区分。
- 词法比较:不解析符号链接、不展开 `~` 与环境变量、不支持通配符。
- 作用点仅两处:`create`(总是检查)、`update`(**仅当 `command` 发生变化**;存量服务即使不在白名单内,仍可经 API 改其他字段)。
- 配置文件中的既有定义启动时**不校验**(文件是受信通道,保证升级不因白名单配错而丢服务)。

### 错误与告警

- 操作权限访问须全功能的端点:`403` + JSON(`WardenError::Forbidden`)。`401` 保持纯文本 `invalid or missing token`(既有契约,不改)。
- 路径检查不通过:`400` + JSON,`message` 给出命令、不通过的原因、当前允许项、如何放行。
- 配置告警抽成纯函数 `daemon_auth_warnings`:`serve_with_shutdown`(启动路径唯一入口)与 `routes_service::reload`(reload 可见)各记一次;不放在 `Config::validate`——反代面板/证书探测会反复 `Config::load` 重读配置,放 validate 会每次刷屏,桌面版启动也会 validate + serve 各发一遍。

## 决策点

| # | 决策 | 理由 |
|---|---|---|
| D1 | 默认关闭,未配置时行为不变 | warden 已稳定在用,升级零风险 |
| D2 | 判定集中在中间件 + 纯函数放行表 + 默认拒绝 | 改动面最小;新端点自动仅全功能可用 |
| D3 | 操作权限含 `start-all` / `stop-all` | 属于启停能力的一部分(会把 `auto_start = false` 的服务也拉起来,由持有者自行把握) |
| D4 | `get_config`、`config-file` 归全功能 | 前者明文返回 `environment`,后者可读写任意路径 |
| D5 | `config/reload` 归全功能 | reload 会按文件增删运行时服务,不属于「启停既有服务」 |
| D6 | 403 走 `WardenError::Forbidden`;401 不动 | 库层错误统一 `WardenError`;AGENT-GUIDE 明确「401 是纯文本,勿盲目解析」 |
| D7 | 空 `operator_token` = 未配置;与 `auth_token` 相同按全功能并告警 | 否则 `Authorization: Bearer `(空值)即可获得操作权限 |
| D8 | 白名单只作用于 API 写入;文件既有定义不校验 | 兼容现有部署(`socat`、`python3`、`node` 等);避免配错导致服务被丢 |
| D9 | 白名单按路径分量、词法比较、全部无效则拒绝 | 字符串前缀会误放行(`/opt/app` ↔ `/opt/application/x`);fail-closed |
| D10 | 启动告警在 tracing 就绪后补发 | 与日志保留清理同一教训 |
| D11 | 常数时间比较本批不做 | 聚焦最小改动;记为已知限制 |
| D12 | 不改 Web UI / TUI / desktop | 前端已能显示后端 `message`;把改动面留在库层 |

## TDD 步骤

- [x] 1. 命令路径白名单:失败测试(单测 + e2e)→ 实现(`config.rs` / `api/mod.rs` / `routes_service.rs`)→ 门禁 → 提交
- [x] 2. 操作权限 token:失败测试(单测 + e2e 全路由矩阵)→ 实现(`config.rs` / `auth.rs` / `error.rs` / `api/mod.rs` / `lib.rs`)→ 门禁 → 提交
- [x] 3. 文档:AGENT-GUIDE、DESIGN、README、packaging README、示例/demo 配置、ROADMAP;发行包验证

## 测试矩阵

| 场景 | 期望 |
|---|---|
| 未配置 `operator_token`,任意非 `auth_token` 的 Bearer | 401(与旧版一致) |
| `auth_token` | 全部端点行为不变 |
| `operator_token` + 放行表内端点 | 200 |
| `operator_token` + 放行表外端点(含全部 PUT/DELETE、新增服务、`get_config`、`config-file`、reload、反代/证书写) | 403,配置文件字节不变 |
| `operator_token = ""`,`Authorization: Bearer ` | 401 |
| `operator_token == auth_token` | 按全功能,启动告警 |
| `operator_token` + 中文/空格服务名(URL 编码路径) | 200/403 按端点放行表;解码后含 `/`、`\`、`.`/`..`、控制字符或非法转义 | 403 |
| 白名单未配置 | API 新增任意命令通过路径检查 |
| 白名单配置,命令在允许目录下 / 等于允许文件 | 通过 |
| 白名单配置,命令非绝对 / 含 `..` / 同前缀相邻目录 / 全部允许项无效 | 400,原因含命令与允许项 |
| `update` 未改 `command`(存量服务不在白名单内) | 通过 |
| `update` 把 `command` 换成白名单外 | 400 |

e2e 安全约束:凡会触达写端点的用例,`build_state` 必须显式传入临时目录内的配置路径——
传 `None` 时查找链最后一级是 `~/.config/warden/services.toml`(即生产配置)。

## 发布与回滚

1. 临时实例冒烟(不配新字段 = 行为不变;操作 token 放行/拒绝;白名单拒绝原因)。
2. 与日志保留合并一次重启上线,同时轮换 `auth_token`、加 `operator_token`;白名单稳定后再开。
3. 上线前排练:生产配置副本起临时实例(改端口、`auto_start = false`、去 `[proxy]`、临时 data/log 目录),
   新旧两个二进制各读一遍——新二进制验证两种 token,旧二进制验证回滚可行(忽略未知字段)。
4. 回滚:还原旧二进制并重启,配置无需回退。

止血与发布解耦:轮换 token 不依赖新版本;发布推迟则先在 nginx 对管理入口加 IP 白名单。

## 已知限制

- 路径白名单不是安全边界:放行解释器(`python3`、`node`)或脚本后,`args` 与 `environment` 不受约束。
- token 比较非常数时间(D11)。
- 新字段属启动期配置,改动需重启 daemon,`config/reload` 不重读本段。
- 操作权限可读日志与反代/证书只读面板(`renew_command` 字符串可见;`GET /proxy/cert` 会触发一次 `lego --version` 探测,有 30s 缓存)。

## 实施记录(2026-12-22)

两步各自先写失败测试、确认红灯后再实现:白名单(桩返回 `Ok` 时 5 个单测 + 3 个 e2e 失败)、
操作权限(token 字段尚不存在时 2 个 e2e + 2 个单测失败)。两项功能各一个原子提交,日志保留清理先行单独提交。

**偏差与教训**

1. 用闭包过滤空 token(`|t: &Option<String>| t.as_deref().filter(..)`)时返回借用触发生命周期推断失败,
   改为独立函数 `configured_token`;e2e 里构造用例的闭包同理改为嵌套函数。
2. e2e 里"路径不规整"的变体(末尾斜杠、空段)在路由层就不匹配——返 404 且不经过中间件,
   所以改由 `operator_allowed` 的单测矩阵覆盖;e2e 只保留路由可匹配的端点。
3. 门禁命令把 clippy 输出接进 `tail` 会掩盖非零退出码:白名单提交时一度"测试全绿、clippy 红灯"而链路未中断
   (`cloned_ref_to_slice_refs` 出在新 e2e 里)。之后一律显式取 clippy 退出码。
4. 冒烟脚本在命令替换的子 shell 里启动实例,`PIDS` 数组没传回父进程,`trap` 清理未生效——残留的 6 个临时实例
   (均无托管服务、随机端口)已按 exe 路径逐个核对后终止,生产实例未受影响。以后在父 shell 记录 PID。

**验证(首轮,审查修复前)**

- `cargo fmt --all --check` / `cargo clippy --all-targets --jobs 6 -- -D warnings` / `cargo test --jobs 6`:
  默认形态 **264 passed**、`--no-default-features` 形态 **185 passed**,均 0 failed。
- release 构建 + 真实二进制冒烟(临时实例、随机端口)22 项:不配新字段时行为不变;操作权限的放行与拒绝;
  403 为 JSON 且被拒请求不改配置文件;白名单外的命令 400 且原因含命令与允许项;配置疏漏的启动告警可见。
- `./scripts/package-cli-dist.sh --bin-dir target/release --platform linux-x86_64` 退出码 0,包内文档与示例配置已含新字段。

**深度审查修复(2026-12-22 第二轮)**

1. **操作权限拒绝百分号编码名称(功能缺陷)**:`operator_allowed` 的路径参数改为一律先做一次百分号解码,解码后为空、`.`/`..`、含 `/`/`\`/NUL/控制字符或非法转义仍拒绝;中文/空格等 `encodeURIComponent` 名称可正常查看与启停。单测新增编码放行/拒绝矩阵,e2e 新增中文服务名启停用例。
2. **warden 滚动日志名 UTC vs 清理截止日本地日**:`purge_expired_logs` 改为分别接收 `today_local`(服务日志)与 `today_utc`(tracing-appender 生成的 `warden.log.*`/`proxy-access.log.*`),`spawn_log_retention` 从同一时刻的 `Local::now()` 派生两者;新增跨时区边界单测(本地已跨日、UTC 未跨日不得提前删)。
3. **日期解析过宽**:`parse_dated_log_name` 改为严格校验 10 字节 `YYYY-MM-DD` + round-trip,拒绝 `2026-1-1`、`2026-12-8`、`+2026-12-08`、`-0001-01-01` 等 chrono 能解析但非 warden 生成格式的名字;单测扩展。
4. **Windows demo 配置示例为 POSIX 路径**:`config/services.demo.windows.toml` 改为 `["C:/Tools"]`,`services.example.toml` 注明按平台填写绝对路径。
5. **启动告警重复/刷屏**:`daemon_auth_warnings` 与 `retention_days_warning` 移出 `Config::validate`(反代面板/证书探测每次 `Config::load` 会重读文件导致每次刷屏,桌面版还会 validate + serve 各发一遍);改由 `serve_with_shutdown`/`spawn_log_retention`(启动唯一入口)与 `routes_service::reload` 记录。
6. **Unix 末尾反斜杠误判**:`validate_command_path` 改用 `std::path::is_separator` 判断末尾分隔符,Unix 上 `\` 不再被当成路径分隔符误拒;新增 unix-only 单测。
7. **杂项**:`daemon_auth_warnings` 去掉多余的 `String` clone;删除 auth 单测里重复的 `POST /api/v1/services` 用例;AGENT-GUIDE 状态码表 400 行归位。
8. **项目流程说明(经用户授权)**:`CLAUDE.md`「常见流程 → 新增 API 端点」补充:新端点默认仅全功能 token 可用,需对操作权限开放时登记 `operator_allowed` 放行表并补单测矩阵。

**验证(第二轮,审查修复后)**:

- `cargo fmt --all --check` 退出 0;`cargo clippy --all-targets --jobs 6 -- -D warnings` 与 `--no-default-features` 形态均退出 0;
  `cargo test --jobs 6` 默认 **268 passed**、`--no-default-features` **189 passed**,0 failed(比首轮多 4 个回归用例)。
- `cargo build --release --jobs 6` 与 `package-cli-dist.sh --platform linux-x86_64` 均退出 0,包内 `AGENT-GUIDE.md` 与示例配置为修复后文本。
- release 二进制针对性冒烟(临时实例、随机端口;配置 `log_retention_days = 1`、两 token 相同):
  启动时两类告警各 1 次 → `GET /api/v1/proxy/cert`(内部重读配置)后仍各 1 次 → `POST /api/v1/config/reload` 后各 2 次;
  中文服务名的百分号编码路径 `GET` 返回 200。首轮的 22 项完整冒烟未重跑。

**未覆盖**

- Windows:路径大小写不敏感分支的单测(`#[cfg(windows)]`)只在 CI 运行;本地只验 Linux。
- desktop crate 本机无法编译(缺 GTK,既有环境缺口),由 CI 覆盖。
- `.github/workflows/release.yml` 的发包步骤只在打 tag 时执行,未本地验证。
- 双平台 CI(windows + ubuntu)以推送后的 GitHub Actions 结果为准;本地只验 Linux。

**未做**

- 常数时间比较(D11)、UI 按角色隐藏按钮、审计中的真实来源 IP。

**部署状态**:尚未上线。上线步骤见「发布与回滚」。
