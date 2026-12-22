//! 日志保留清理:按文件名日期删除过期的轮转日志(磁盘上限控制)。
//!
//! 覆盖两类 warden 自己产生、命名可判定的日志:
//! - 被监护服务日志:`<data_dir>/logs/<服务名>/<YYYY-MM-DD>.log`(`RollingFile` 落盘)
//! - warden 自身日志:`<log_dir>/warden.log.<YYYY-MM-DD>`、`<log_dir>/proxy-access.log.<YYYY-MM-DD>`
//!
//! 安全约束(宁可不删,不可错删):
//! - 只认上述精确命名;未带日期、命名不符或日期非法的文件(如用户程序自写的 `my-app.log`)永不删除;
//! - 最近 24 小时仍被修改的文件跳过(活跃文件护栏;修改时间读不到或在未来也跳过);
//! - 只删常规文件,不跟随符号链接;服务日志固定只扫一层服务子目录。
//! - `log_retention_days = 0`(缺省)完全关闭;启用时最小 2 天,避免删到当天/昨天。

use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{Days, Local, NaiveDate, Utc};
use tokio_util::sync::CancellationToken;

/// 启用时的最小保留天数(1 天会把昨天的日志也删掉,过于激进)。
pub(crate) const MIN_RETENTION_DAYS: u32 = 2;

/// 清理周期:启动时立即一轮,此后每 6 小时(成本仅目录 stat,可忽略)。
const SWEEP_PERIOD: Duration = Duration::from_secs(6 * 60 * 60);

/// 活跃文件窗口:最近 24 小时内修改过的文件不删。
const ACTIVE_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// 日志文件名风格:按目录区分,不收宽(避免误删其他命名文件)。
#[derive(Clone, Copy)]
enum LogNameKind {
    /// 服务日志:`<YYYY-MM-DD>.log`
    ServiceDaily,
    /// warden 自身滚动日志:`warden.log.<YYYY-MM-DD>` / `proxy-access.log.<YYYY-MM-DD>`
    WardenRolling,
}

/// 配置值 → 实际生效天数:`0` = 关闭;小于最小值的按最小值执行。
fn effective_retention_days(configured: u32) -> Option<u32> {
    match configured {
        0 => None,
        n if n < MIN_RETENTION_DAYS => Some(MIN_RETENTION_DAYS),
        n => Some(n),
    }
}

/// 配置值被钳制时的告警文案;未启用或无需钳制返回 None。
/// 纯函数:`spawn_log_retention`(启动路径唯一一次)与 `routes_service::reload`
/// (reload 时可见)共用;不放在 `Config::validate`,避免反代面板/证书探测等
/// 每次重读配置都重复刷屏。
pub(crate) fn retention_days_warning(configured: u32) -> Option<String> {
    let days = effective_retention_days(configured)?;
    (days > configured)
        .then(|| format!("log_retention_days={configured} 过小(仅保留当天),按最小 {days} 天执行"))
}

/// 单轮清理统计(供日志与测试断言)。
#[derive(Debug, Default, PartialEq, Eq)]
struct PurgeReport {
    /// 已删除文件数
    removed: usize,
    /// 释放字节数
    bytes: u64,
    /// 失败明细(路径 + 原因)
    errors: Vec<String>,
}

/// 清理一轮:删除文件名日期不晚于「今天 - retention_days」的日志。
///
/// 两类的文件名日期时区不同,截止日分开计算:
/// - 服务日志(`RollingFile`,`logs.rs` 用 `Local::now()`)按 `today_local`;
/// - warden 自身滚动日志(`tracing-appender` 用 UTC 文件名)按 `today_utc`。
///
/// `today_local`/`today_utc` 由调用方注入(测试可确定);`data_dir`/`log_dir`
/// 传 None 表示该侧未启用(空串配置语义:不落盘/不写文件日志)。仅清理、不创建目录。
fn purge_expired_logs(
    data_dir: Option<&Path>,
    log_dir: Option<&Path>,
    today_local: NaiveDate,
    today_utc: NaiveDate,
    retention_days: u32,
) -> PurgeReport {
    let mut report = PurgeReport::default();
    let Some(days) = effective_retention_days(retention_days) else {
        return report;
    };
    // 配置笔误(天数超出 NaiveDate 可表示范围)不得 panic
    let (Some(cutoff_local), Some(cutoff_utc)) = (
        today_local.checked_sub_days(Days::new(u64::from(days))),
        today_utc.checked_sub_days(Days::new(u64::from(days))),
    ) else {
        report
            .errors
            .push(format!("log_retention_days={days} 超出日期范围,跳过清理"));
        return report;
    };
    let now = SystemTime::now();
    if let Some(data_dir) = data_dir {
        purge_service_logs(&data_dir.join("logs"), cutoff_local, now, &mut report);
    }
    if let Some(log_dir) = log_dir {
        purge_dated_files(
            log_dir,
            LogNameKind::WardenRolling,
            cutoff_utc,
            now,
            &mut report,
        );
    }
    report
}

/// 后台 task:启用时启动即清理一轮,此后每 6 小时一次,随 shutdown 退出。
/// 未启用(0)返回 None,不创建 task。
pub(crate) fn spawn_log_retention(
    data_dir: &str,
    log_dir: &str,
    configured_days: u32,
    shutdown: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    let days = effective_retention_days(configured_days)?;
    // 启动路径的配置告警统一在日志就绪后发出(不放 Config::validate,避免重读配置刷屏)
    if let Some(w) = retention_days_warning(configured_days) {
        tracing::warn!("[logs] {w}");
    }
    let data = (!data_dir.is_empty()).then(|| PathBuf::from(data_dir));
    let logs = (!log_dir.is_empty()).then(|| PathBuf::from(log_dir));
    tracing::info!(
        "[logs] 日志保留已启用:保留 {days} 天(服务日志 {} + warden 日志 {})",
        data.as_deref().map_or_else(
            || "未落盘".to_string(),
            |p| p.join("logs").display().to_string()
        ),
        logs.as_deref()
            .map_or_else(|| "未启用".to_string(), |p| p.display().to_string()),
    );
    Some(tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP_PERIOD);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => {
                    let now = Local::now();
                    let report = purge_expired_logs(
                        data.as_deref(),
                        logs.as_deref(),
                        now.date_naive(),
                        now.with_timezone(&Utc).date_naive(),
                        days,
                    );
                    if report.removed > 0 {
                        tracing::info!(
                            "[logs] 保留清理:删除 {} 个过期日志,释放 {} 字节",
                            report.removed,
                            report.bytes
                        );
                    }
                    for e in report.errors {
                        tracing::warn!("[logs] 保留清理失败:{e}");
                    }
                }
            }
        }
        tracing::info!("[logs] 日志保留 task 退出");
    }))
}

/// 服务日志目录固定一层:`<root>/<服务名>/<日期>.log`,不递归(避免误伤用户子目录)。
fn purge_service_logs(root: &Path, cutoff: NaiveDate, now: SystemTime, report: &mut PurgeReport) {
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            report
                .errors
                .push(format!("读取 {} 失败:{e}", root.display()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                report
                    .errors
                    .push(format!("遍历 {} 失败:{e}", root.display()));
                continue;
            }
        };
        // 符号链接不当作服务目录(file_type 不跟随),避免清理穿透到目录外
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            purge_dated_files(
                &entry.path(),
                LogNameKind::ServiceDaily,
                cutoff,
                now,
                report,
            );
        }
    }
}

/// 删除 `dir` 顶层中文件名日期不晚于 `cutoff` 的轮转日志(命名须符合 `kind`)。
fn purge_dated_files(
    dir: &Path,
    kind: LogNameKind,
    cutoff: NaiveDate,
    now: SystemTime,
    report: &mut PurgeReport,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            report
                .errors
                .push(format!("读取 {} 失败:{e}", dir.display()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                report
                    .errors
                    .push(format!("遍历 {} 失败:{e}", dir.display()));
                continue;
            }
        };
        let file_name = entry.file_name();
        // 非 UTF-8 文件名不判定、不删除
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(date) = parse_dated_log_name(name, kind) else {
            continue;
        };
        if date > cutoff {
            continue; // 尚在保留窗口内
        }
        // DirEntry::metadata 不跟随符号链接;只删常规文件
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(e) => {
                report
                    .errors
                    .push(format!("读取元数据 {} 失败:{e}", entry.path().display()));
                continue;
            }
        };
        if !meta.is_file() || is_active_file(&meta, now) {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => {
                report.removed += 1;
                report.bytes += meta.len();
            }
            Err(e) => report
                .errors
                .push(format!("删除 {} 失败:{e}", entry.path().display())),
        }
    }
}

/// 活跃文件判定:最近 24 小时内修改过即视为活跃,不删。
/// 修改时间读不到或在未来(时钟回拨)时同样按活跃处理——清理宁可少删。
fn is_active_file(meta: &Metadata, now: SystemTime) -> bool {
    match meta.modified() {
        Ok(modified) => match now.duration_since(modified) {
            Ok(age) => age < ACTIVE_WINDOW,
            Err(_) => true,
        },
        Err(_) => true,
    }
}

/// 按目录风格解析文件名日期:
/// - `ServiceDaily`:`<YYYY-MM-DD>.log`
/// - `WardenRolling`:`warden.log.<YYYY-MM-DD>` / `proxy-access.log.<YYYY-MM-DD>`
///
/// 其他名字(未带日期、命名不符、日期非法、带压缩后缀等)返回 None → 永不删除。
fn parse_dated_log_name(name: &str, kind: LogNameKind) -> Option<NaiveDate> {
    match kind {
        LogNameKind::ServiceDaily => {
            let stem = name.strip_suffix(".log")?;
            parse_canonical_iso_date(stem)
        }
        LogNameKind::WardenRolling => {
            let tail = name
                .strip_prefix("warden.log.")
                .or_else(|| name.strip_prefix("proxy-access.log."))?;
            parse_canonical_iso_date(tail)
        }
    }
}

/// 严格解析 `YYYY-MM-DD`:chrono 的 `%m`/`%d`/`%Y` 解析较宽松(接受 1 位月日、
/// 带符号年份),而 warden 只生成定长 10 字节零填充格式;先按字节形状筛选,
/// 再 round-trip 校验,保证宁可不删。
fn parse_canonical_iso_date(s: &str) -> Option<NaiveDate> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    if !b
        .iter()
        .enumerate()
        .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        return None;
    }
    let date = NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
    (date.format("%Y-%m-%d").to_string() == s).then_some(date)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_root(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("warden-retention-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn set_mtime(path: &Path, mtime: SystemTime) {
        let f = fs::OpenOptions::new().append(true).open(path).unwrap();
        f.set_modified(mtime).unwrap();
    }

    /// 写文件并回拨 mtime(避开「最近 24h = 活跃」护栏,模拟历史日志)。
    fn write_file(path: &Path, content: &str, age: Duration) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
        set_mtime(path, SystemTime::now() - age);
    }

    const OLD: Duration = Duration::from_secs(30 * 24 * 60 * 60);

    #[test]
    fn effective_retention_days_disables_zero_and_clamps_one() {
        assert_eq!(effective_retention_days(0), None);
        assert_eq!(effective_retention_days(1), Some(MIN_RETENTION_DAYS));
        assert_eq!(effective_retention_days(14), Some(14));
    }

    #[test]
    fn retention_days_warning_only_for_sub_minimum_enabled_values() {
        assert_eq!(retention_days_warning(0), None);
        assert_eq!(retention_days_warning(2), None);
        assert_eq!(retention_days_warning(14), None);
        let msg = retention_days_warning(1).expect("1 天应告警");
        assert!(msg.contains("log_retention_days=1"), "{msg}");
        assert!(msg.contains("2 天"), "{msg}");
    }

    #[test]
    fn parse_dated_log_name_matches_layout_per_kind() {
        let expected = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        assert_eq!(
            parse_dated_log_name("2026-12-08.log", LogNameKind::ServiceDaily),
            Some(expected)
        );
        // 服务目录不认 rolling 命名
        assert_eq!(
            parse_dated_log_name("warden.log.2026-12-08", LogNameKind::ServiceDaily),
            None
        );
        // log_dir 只认 warden / proxy-access 两个前缀
        assert_eq!(
            parse_dated_log_name("warden.log.2026-12-08", LogNameKind::WardenRolling),
            Some(expected)
        );
        assert_eq!(
            parse_dated_log_name("proxy-access.log.2026-12-08", LogNameKind::WardenRolling),
            Some(expected)
        );
        assert_eq!(
            parse_dated_log_name("other.log.2026-12-08", LogNameKind::WardenRolling),
            None
        );
        assert_eq!(
            parse_dated_log_name("2026-12-08.log", LogNameKind::WardenRolling),
            None
        );
        assert_eq!(
            parse_dated_log_name("my-app.log", LogNameKind::WardenRolling),
            None
        );
        assert_eq!(
            parse_dated_log_name("2026-12-08.log.gz", LogNameKind::ServiceDaily),
            None
        );
        assert_eq!(
            parse_dated_log_name("warden.log.2026-13-08", LogNameKind::WardenRolling),
            None
        );
        assert_eq!(
            parse_dated_log_name("2026-12-08.txt", LogNameKind::ServiceDaily),
            None
        );
        // chrono 的 %m/%d/%Y 解析较宽松(接受 1 位/带符号年份);必须只认严格 YYYY-MM-DD
        for bad in [
            "2026-1-1.log",
            "2026-12-8.log",
            "+2026-12-08.log",
            "-0001-01-01.log",
        ] {
            assert_eq!(
                parse_dated_log_name(bad, LogNameKind::ServiceDaily),
                None,
                "{bad} 不是 warden 生成格式,不得删除"
            );
        }
        assert_eq!(
            parse_dated_log_name("warden.log.2026-1-1", LogNameKind::WardenRolling),
            None
        );
    }

    /// 意图:删除边界 = 文件名日期 <= 今天-14(账龄满 14 天),未带日期文件原样保留。
    #[test]
    fn purge_removes_only_expired_dated_files() {
        let root = temp_root("purge");
        let data = root.join("data");
        let logs = root.join("logs");
        write_file(
            &data.join("logs/svc-a/2026-12-08.log"),
            "expired today-14",
            OLD,
        );
        write_file(
            &data.join("logs/svc-a/2026-12-09.log"),
            "kept today-13",
            OLD,
        );
        write_file(&data.join("logs/svc-a/latest.log"), "undated keep", OLD);
        write_file(&data.join("logs/svc-b/2026-11-01.log"), "expired", OLD);
        write_file(&logs.join("warden.log.2026-12-08"), "expired", OLD);
        write_file(&logs.join("warden.log.2026-12-09"), "kept", OLD);
        write_file(&logs.join("proxy-access.log.2026-10-01"), "expired", OLD);
        write_file(&logs.join("vl-gateway.log"), "undated keep", OLD);

        let today = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let report = purge_expired_logs(Some(&data), Some(&logs), today, today, 14);

        assert_eq!(report.removed, 4);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!data.join("logs/svc-a/2026-12-08.log").exists());
        assert!(!data.join("logs/svc-b/2026-11-01.log").exists());
        assert!(!logs.join("warden.log.2026-12-08").exists());
        assert!(!logs.join("proxy-access.log.2026-10-01").exists());
        assert!(data.join("logs/svc-a/2026-12-09.log").exists());
        assert!(data.join("logs/svc-a/latest.log").exists());
        assert!(logs.join("warden.log.2026-12-09").exists());
        assert!(logs.join("vl-gateway.log").exists());

        let _ = fs::remove_dir_all(&root);
    }

    /// 意图:服务日志文件名是本地日期,warden/proxy 滚动日志文件名是 UTC 日期
    /// (tracing-appender);本地已跨日而 UTC 尚未跨日时,不得按本地截止日提前删 warden 日志。
    #[test]
    fn purge_uses_local_today_for_service_logs_and_utc_today_for_warden_logs() {
        let root = temp_root("tz");
        let data = root.join("data");
        let logs = root.join("logs");
        write_file(&data.join("logs/svc/2026-12-08.log"), "local expired", OLD);
        write_file(&data.join("logs/svc/2026-12-09.log"), "local kept", OLD);
        write_file(&logs.join("warden.log.2026-12-07"), "utc expired", OLD);
        write_file(&logs.join("warden.log.2026-12-08"), "utc kept", OLD);
        write_file(
            &logs.join("proxy-access.log.2026-12-07"),
            "utc expired",
            OLD,
        );
        // 本地 12-22 00:30(CST +0800,UTC 仍是 12-21):本地 cutoff=12-08,UTC cutoff=12-07
        let today_local = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let today_utc = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        let report = purge_expired_logs(Some(&data), Some(&logs), today_local, today_utc, 14);

        assert_eq!(report.removed, 3, "{:?}", report.errors);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!data.join("logs/svc/2026-12-08.log").exists());
        assert!(data.join("logs/svc/2026-12-09.log").exists());
        assert!(!logs.join("warden.log.2026-12-07").exists());
        assert!(logs.join("warden.log.2026-12-08").exists());
        assert!(!logs.join("proxy-access.log.2026-12-07").exists());

        let _ = fs::remove_dir_all(&root);
    }

    /// 意图:只认文档声明的三种命名;服务日志只扫一层;错位命名/嵌套子目录/散文件不删。
    #[test]
    fn purge_only_scans_known_names_and_one_service_level() {
        let root = temp_root("names");
        let data = root.join("data");
        let logs = root.join("logs");
        // 应保留:服务目录里的 rolling 命名、嵌套子目录、data/logs 顶层散文件
        write_file(
            &data.join("logs/svc/foo.log.2026-01-01"),
            "rolling name in service dir",
            OLD,
        );
        write_file(&data.join("logs/svc/sub/2026-01-01.log"), "nested", OLD);
        write_file(
            &data.join("logs/2026-01-01.log"),
            "stray at data/logs root",
            OLD,
        );
        // 应保留:log_dir 只认 warden / proxy-access 前缀
        write_file(
            &logs.join("2026-01-01.log"),
            "service-style name in log dir",
            OLD,
        );
        write_file(&logs.join("other.log.2026-01-01"), "unknown prefix", OLD);
        // 应删除:两种合法 rolling 命名
        write_file(&logs.join("warden.log.2026-01-01"), "expired", OLD);
        write_file(&logs.join("proxy-access.log.2026-01-01"), "expired", OLD);

        let today = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let report = purge_expired_logs(Some(&data), Some(&logs), today, today, 14);

        assert_eq!(report.removed, 2);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(data.join("logs/svc/foo.log.2026-01-01").exists());
        assert!(data.join("logs/svc/sub/2026-01-01.log").exists());
        assert!(data.join("logs/2026-01-01.log").exists());
        assert!(logs.join("2026-01-01.log").exists());
        assert!(logs.join("other.log.2026-01-01").exists());
        assert!(!logs.join("warden.log.2026-01-01").exists());
        assert!(!logs.join("proxy-access.log.2026-01-01").exists());

        let _ = fs::remove_dir_all(&root);
    }

    /// 意图:文件名日期早已过期但 24h 内仍被写入 → 活跃文件,不删(防删正在写的日志)。
    #[test]
    fn purge_skips_recently_modified_files() {
        let root = temp_root("active");
        let data = root.join("data");
        write_file(
            &data.join("logs/svc/2026-09-01.log"),
            "still writing",
            Duration::ZERO,
        );
        let today = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let report = purge_expired_logs(Some(&data), None, today, today, 14);
        assert_eq!(report.removed, 0);
        assert!(data.join("logs/svc/2026-09-01.log").exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// 意图:mtime 在未来(时钟回拨)按活跃处理,不删。
    #[test]
    fn purge_skips_files_with_future_mtime() {
        let root = temp_root("future");
        let data = root.join("data");
        let path = data.join("logs/svc/2026-01-01.log");
        write_file(&path, "clock skew", OLD);
        set_mtime(&path, SystemTime::now() + Duration::from_secs(3600));
        let today = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let report = purge_expired_logs(Some(&data), None, today, today, 14);
        assert_eq!(report.removed, 0);
        assert!(path.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn purge_missing_dirs_and_disabled_retention_are_noops() {
        let root = temp_root("noop");
        let data = root.join("data");
        let expired = data.join("logs/svc/2026-01-01.log");
        write_file(&expired, "old", OLD);
        let today = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();

        // 0 = 关闭:目录存在且有可删文件也不动
        let report = purge_expired_logs(Some(&data), None, today, today, 0);
        assert_eq!(report, PurgeReport::default());
        assert!(expired.exists());

        // 目录不存在:静默跳过,无错误
        let missing_data = root.join("missing-data");
        let missing_logs = root.join("missing-logs");
        let report = purge_expired_logs(Some(&missing_data), Some(&missing_logs), today, today, 14);
        assert_eq!(report, PurgeReport::default());

        let _ = fs::remove_dir_all(&root);
    }

    /// 意图:天数超出 NaiveDate 范围时报告错误而非 panic,且不删任何文件。
    #[test]
    fn purge_huge_retention_days_reports_error_without_panicking() {
        let root = temp_root("huge");
        let data = root.join("data");
        let expired = data.join("logs/svc/2026-01-01.log");
        write_file(&expired, "old", OLD);
        let today = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let report = purge_expired_logs(Some(&data), None, today, today, u32::MAX);
        assert_eq!(report.removed, 0);
        assert_eq!(report.errors.len(), 1);
        assert!(expired.exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// 意图:清理不跟随符号链接——链接的服务目录不穿透,链接的日志文件不当常规文件删。
    #[cfg(unix)]
    #[test]
    fn purge_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;
        let root = temp_root("symlink");
        let data = root.join("data");
        let outside = root.join("outside");
        write_file(&outside.join("2026-01-01.log"), "outside dir", OLD);
        write_file(&root.join("real-target.log"), "target", OLD);
        fs::create_dir_all(data.join("logs/svc")).unwrap();
        symlink(&outside, data.join("logs/linked-svc")).unwrap();
        symlink(
            root.join("real-target.log"),
            data.join("logs/svc/2026-01-01.log"),
        )
        .unwrap();

        let today = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let report = purge_expired_logs(Some(&data), None, today, today, 14);

        assert_eq!(report.removed, 0);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(outside.join("2026-01-01.log").exists());
        assert!(root.join("real-target.log").exists());
        let _ = fs::remove_dir_all(&root);
    }
}
