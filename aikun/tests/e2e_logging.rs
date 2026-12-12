//! 日志落盘(端到端):设了 `AIKUN_LOG_FILE` 时,stdout 之外再写一份不带颜色码的
//! 文件。2026-12-12 实录:正式机的日志只有 tmux 回滚区(上限 2000 行),出事时段
//! 一行都没剩下。

mod common;

use common::TestApp;
use std::time::{Duration, Instant};

fn nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// 日志文件在 stdout 之外另写一份;上级目录自动创建;没有 ANSI 颜色码。
#[tokio::test]
async fn log_file_mirrors_stdout_without_ansi() {
    let dir =
        std::env::temp_dir().join(format!("aikun-e2e-log-{}-{}", std::process::id(), nanos()));
    let path = dir.join("logs/nested/aikun.log");
    let app = TestApp::spawn_with_env(&[
        ("AIKUN_LOG_FILE", path.to_str().unwrap()),
        ("RUST_LOG", "aikun=info,tower_http=info"),
    ])
    .await;

    let deadline = Instant::now() + Duration::from_secs(15);
    let text = loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && text.contains("Starting Aikun")
        {
            break text;
        }
        assert!(
            Instant::now() < deadline,
            "日志文件里没等到启动行:{:?}",
            std::fs::read_to_string(&path)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(
        text.contains("日志同时写入"),
        "启动时要说明日志落在哪:{text}"
    );
    assert!(
        !text.contains('\x1b'),
        "文件这份不该有 ANSI 颜色码:\n{text}"
    );

    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 设置有误(上限不是正整数)不影响启动:只写 stdout,并在 stdout 里说明原因。
#[tokio::test]
async fn invalid_log_settings_fall_back_to_stdout_only() {
    let dir = std::env::temp_dir().join(format!(
        "aikun-e2e-badlog-{}-{}",
        std::process::id(),
        nanos()
    ));
    let path = dir.join("aikun.log");
    let app = TestApp::spawn_capturing_logs(&[
        ("AIKUN_LOG_FILE", path.to_str().unwrap()),
        ("AIKUN_LOG_MAX_MB", "0"),
        ("RUST_LOG", "aikun=info,tower_http=info"),
    ])
    .await;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let text = app.log_text();
        if text.contains("日志落盘设置有误") {
            assert!(text.contains("AIKUN_LOG_MAX_MB"), "{text}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "stdout 里没等到设置有误的说明:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        !path.exists(),
        "设置有误时不该建出日志文件:{:?}",
        std::fs::read_to_string(&path)
    );
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}
