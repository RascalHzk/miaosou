//! 搜索活跃度跟踪：v1 版 `search_activity.rs`
//!
//! 上游用它决定「长时间无搜索时把内存中的索引刷盘 / 释放」。
//! 本仓用于空闲快照：`main.rs` 起一个低频线程，`search_idles()` 为真时
//! 调用 `IndexHandle::snapshot()`，降低崩溃/掉电时丢失的增量。

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// 超过 5 分钟没有搜索视为空闲
pub const IDLE_FLUSH_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// 空闲检查的轮询间隔（避免为它起一个高频线程）。
pub const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(60);

static LAST_SEARCH_AT_MS: AtomicU64 = AtomicU64::new(0);

pub fn note_search_activity() {
    LAST_SEARCH_AT_MS.store(unix_ms_now(), Ordering::Relaxed);
}

pub fn search_idles() -> bool {
    elapsed_since_last_search().is_some_and(|elapsed| elapsed >= IDLE_FLUSH_INTERVAL)
}

fn elapsed_since_last_search() -> Option<Duration> {
    let last = LAST_SEARCH_AT_MS.load(Ordering::Relaxed);
    if last == 0 {
        return None;
    }
    let now_ms = unix_ms_now();
    Some(Duration::from_millis(now_ms.saturating_sub(last)))
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
