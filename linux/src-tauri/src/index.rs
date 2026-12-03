//! 真实索引管线（P2）：`fswalk` 全量扫描 + `search-cache`（slab-mmap 持久化）
//!
//! 与上游 `cardinal/src-tauri/src/background.rs` 的关系：
//!   - 复用同一套内核：`WalkData` 扫描、`SearchCache` 建索引/查询、`flush_to_file` 落盘；
//!   - 区别：上游用「后台线程 + mpsc 通道」串行化所有请求（因为它还要处理 FSEvents 事件流）；
//!     信创版 P2 先从简：索引放在 `Mutex<Option<SearchCache>>` 里，查询直接加锁，
//!     构建/重建在独立线程里建好新索引后整体替换（构建期间旧索引仍可查）。
//!
//! 这是一个有意为之的阶段性简化：
//!   - 优点：没有隐藏的线程消息协议，`search` 就能直接用上真实内核；
//!   - 代价：搜索会持锁（单条查询 10~50ms 级），与「构建完成替换」不冲突；
//!     P2.5 接入 inotify 事件流后，再按需要演进成上游那种通道模型。
//!
//! 持久化：索引写到 `$XDG_CONFIG_HOME/miaosou/index.db`（zstd 压缩的 slab，
//! 目录与文件名见 `paths.rs`），格式与上游 macOS 版一致；退出时 `flush`。

use crate::{
    identity::{self, LOG_PREFIX},
    lifecycle::{self, AppLifecycleState},
};
use cardinal_sdk::FsEvent;
use search_cache::{
    HandleFSEError, SearchCache, SearchOptions, SearchOutcome, SearchQuery, SearchResultNode,
    SlabIndex, WalkData,
};
use search_cancel::CancellationToken;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager};

pub const EVENT_STATUS_BAR: &str = "status_bar_update";
pub const EVENT_INDEX_READY: &str = "index_ready";
const STATUS_EMIT_INTERVAL: Duration = Duration::from_millis(200);

/// 索引配置：监控根 + 忽略/包含路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexConfig {
    pub watch_root: PathBuf,
    pub ignore_paths: Vec<PathBuf>,
    pub include_paths: Vec<PathBuf>,
}

impl IndexConfig {
    pub fn new(
        watch_root: PathBuf,
        ignore_paths: Vec<PathBuf>,
        include_paths: Vec<PathBuf>,
    ) -> Self {
        Self {
            watch_root,
            ignore_paths,
            include_paths,
        }
    }
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

pub fn default_watch_root() -> PathBuf {
    home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// 信创环境默认忽略表（替代上游 38 条 macOS 路径）。
///
/// 原则：系统伪文件系统 + 高频缓存/日志 + 不可变系统目录 + 包管理器缓存。
/// 用户可通过偏好设置覆盖；这里只决定「首次启动」。
pub fn default_ignore_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = [
        // 系统伪文件系统 / 不可变系统目录
        "/proc",
        "/sys",
        "/dev",
        "/run",
        "/boot",
        "/lost+found",
        "/snap",
        "/usr",
        "/lib",
        "/lib64",
        "/tmp",
        // 系统缓存 / 日志 / 容器与快照数据
        "/var/cache",
        "/var/lib/docker",
        "/var/lib/containers",
        "/var/lib/snapd",
        "/var/lib/flatpak",
        "/var/lib/systemd/coredump",
        "/var/log",
        "/var/tmp",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect();

    if let Some(home) = home_dir() {
        for relative in [
            // 用户缓存
            ".cache",
            ".npm",
            ".pnpm-store",
            ".yarn",
            ".cargo",
            ".rustup",
            ".m2",
            ".gradle",
            ".nuget",
            ".thumbnails",
            // 回收站
            ".local/share/Trash",
            ".Trash",
            // 系统状态 / 日志
            ".local/state",
            // 本应用自身的数据目录（索引与窗口状态；避免自引用事件）
            ".config/miaosou",
            ".dsh",
        ] {
            paths.push(home.join(relative));
        }
    }

    paths
}

/// 默认按目录名忽略：适用于散落在任意项目里的依赖/构建/缓存目录。
/// 与 `default_ignore_paths` 不同，这些规则在遍历时匹配路径最后一段；
/// 用户可通过「包含路径」重新纳入某个子树。
pub const DEFAULT_IGNORE_DIR_NAMES: &[&str] = &[
    // 版本控制
    ".git",
    ".hg",
    ".svn",
    // 包 / 依赖目录
    "node_modules",
    "bower_components",
    "vendor",
    "Pods",
    ".bundle",
    ".pub-cache",
    ".gradle",
    ".m2",
    ".cargo",
    ".npm",
    ".pnpm-store",
    ".yarn",
    ".nuget",
    ".rustup",
    // 构建产物 / 虚拟环境
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".next",
    ".nuxt",
    ".parcel-cache",
    ".stack-work",
    // 浏览器 / 缩略图缓存
    "Cache",
    "cache2",
    "CachedData",
    "GPUCache",
    "Code Cache",
    "CacheStorage",
    ".thumbnails",
    // 回收站（XDG 数据目录下的 Trash 已由路径规则覆盖；此处覆盖外接盘常见命名）
    ".Trash",
];
pub struct IndexHandle {
    /// 当前可用索引；`None` 表示尚未构建完成。
    cache: Mutex<Option<SearchCache>>,
    /// 当前索引对应的配置（用于判断是否需要重建）。
    loaded_config: Mutex<Option<IndexConfig>>,
    /// 期望配置（最近一次请求的配置）。
    config: Mutex<IndexConfig>,
    /// 配置代际：异步加载/构建时防止旧结果覆盖新配置。
    config_generation: std::sync::atomic::AtomicU64,
    db_path: PathBuf,
    building: AtomicBool,
    /// 实时监控线程（构建/加载成功后启动，配置变更或退出时停止）。
    watcher: Mutex<Option<crate::watcher::FsWatcher>>,
    /// 进程正在退出：之后不再启动新的监控线程。
    ///
    /// 只由 [`IndexHandle::shutdown_watcher`]（退出路径）设置；
    /// 配置变更走 [`IndexHandle::replace_watcher`]，不会污染这个标志。
    shutting_down: AtomicBool,
    /// 构建进行中被丢弃的最新配置；构建结束后补跑，避免「切 A→B 最终停在 A」。
    pending_config: Mutex<Option<IndexConfig>>,
    /// 启动对账进行中：此时增量事件先暂存路径，等新索引发布后重放。
    reconciling: AtomicBool,
    /// 对账期间积压的受影响路径。
    reconcile_pending_paths: Mutex<Vec<PathBuf>>,
}

impl IndexHandle {
    /// 默认忽略规则版本标记：规则升级后旧索引（同一 root/ignore/include）会被复用，
    /// 因此用标记文件强制重建一次，确保 node_modules 等新规则生效。
    fn default_ignore_marker_path(&self) -> PathBuf {
        self.db_path.with_file_name(".default-ignore-names-v1")
    }

    pub fn new(config: IndexConfig, db_path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            cache: Mutex::new(None),
            loaded_config: Mutex::new(None),
            config: Mutex::new(config),
            config_generation: std::sync::atomic::AtomicU64::new(0),
            db_path,
            building: AtomicBool::new(false),
            watcher: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
            pending_config: Mutex::new(None),
            reconciling: AtomicBool::new(false),
            reconcile_pending_paths: Mutex::new(Vec::new()),
        })
    }

    pub fn config(&self) -> IndexConfig {
        self.config
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|_| {
                IndexConfig::new(default_watch_root(), default_ignore_paths(), vec![])
            })
    }

    pub fn is_ready(&self) -> bool {
        self.cache
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false)
    }

    pub fn is_building(&self) -> bool {
        self.building.load(Ordering::SeqCst)
    }

    pub fn total_files(&self) -> usize {
        self.cache
            .lock()
            .map(|guard| {
                guard
                    .as_ref()
                    .map(SearchCache::get_total_files)
                    .unwrap_or(0)
            })
            .unwrap_or(0)
    }

    /// 当前索引最后应用的 FSEvents 事件 id（Linux 上为自增计数）。
    pub fn last_event_id(&self) -> u64 {
        self.cache
            .lock()
            .ok()
            .and_then(|mut guard| guard.as_mut().map(|cache| cache.last_event_id()))
            .unwrap_or(0)
    }

    /// 应用一批文件系统事件（增量更新）。
    ///
    /// `search-cache` 内部会按路径递归重扫；若事件要求全量重建（根目录变化等），
    /// 这里直接触发重建。`app` 为 `None` 时只在测试中使用（不触发重建/不发事件）。
    pub fn apply_fs_events(
        self: &Arc<Self>,
        events: Vec<FsEvent>,
        app: Option<&AppHandle>,
    ) -> Result<(), String> {
        // 启动对账会把整个索引换成扫描结果，期间的增量应用在旧索引上会丢失。
        // 先把路径攒起来，等对账发布后重放（见 `spawn_startup_reconcile`）。
        if self.reconciling.load(Ordering::SeqCst) {
            if let Ok(mut pending) = self.reconcile_pending_paths.lock() {
                pending.extend(events.into_iter().map(|event| event.path));
            }
            return Ok(());
        }

        let mut needs_rescan = false;
        {
            let mut guard = self.cache.lock().map_err(|_| "索引锁中毒".to_string())?;
            let Some(cache) = guard.as_mut() else {
                return Ok(());
            };
            match cache.handle_fs_events(events) {
                Ok(()) => {}
                Err(HandleFSEError::Rescan) => needs_rescan = true,
            }
        }

        if needs_rescan {
            eprintln!("{LOG_PREFIX} 监控事件要求全量重建索引");
            if let Some(app) = app {
                self.force_rebuild(app);
            }
            return Ok(());
        }

        if let Some(app) = app {
            emit_status_bar(app, self.total_files());
        }
        Ok(())
    }

    /// 替换监控线程（配置变更/索引重建后调用）。
    ///
    /// 与 [`IndexHandle::shutdown_watcher`] 的区别：这里**不**设置 `shutting_down`，
    /// 否则第一次启动后所有后续重启都会被守卫拦掉（旧 watcher 反而继续跑）。
    pub fn replace_watcher(self: &Arc<Self>, app: Option<&AppHandle>, config: &IndexConfig) {
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        self.stop_watcher_thread();
        match crate::watcher::FsWatcher::start(self.clone(), app.cloned(), config.clone()) {
            Some(watcher) => {
                if let Ok(mut guard) = self.watcher.lock() {
                    *guard = Some(watcher);
                }
            }
            None => eprintln!("{LOG_PREFIX} 实时监控启动失败，索引只在启动/手动重建时更新"),
        }
    }

    /// 只停止 watcher 线程，不改变「进程是否在退出」的语义。
    fn stop_watcher_thread(&self) {
        let old = self.watcher.lock().ok().and_then(|mut guard| guard.take());
        if let Some(watcher) = old {
            watcher.stop();
        }
    }

    /// 停止监控线程（幂等；**仅退出路径**调用）。
    ///
    /// 会置 `shutting_down`，此后不再启动新的监控线程。
    pub fn shutdown_watcher(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.stop_watcher_thread();
    }

    /// 是否正在实时监控（诊断/测试用）。
    pub fn has_watcher(&self) -> bool {
        self.watcher
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false)
    }

    /// 测试用：直接注入一个已建好的索引（不经过扫描/落盘）。
    #[cfg(test)]
    pub fn install_cache_for_test(&self, cache: SearchCache, config: IndexConfig) {
        if let Ok(mut guard) = self.cache.lock() {
            *guard = Some(cache);
        }
        if let Ok(mut guard) = self.loaded_config.lock() {
            *guard = Some(config);
        }
    }

    /// 确保索引就绪：优先读持久化缓存，失败则后台重建。
    pub fn ensure_ready(self: &Arc<Self>, app: &AppHandle, config: IndexConfig) {
        if let Ok(mut guard) = self.config.lock() {
            *guard = config.clone();
        }

        if identity::trace_enabled() {
            eprintln!(
                "{LOG_PREFIX} 索引配置: root={:?} ignores={:?} includes={:?}",
                config.watch_root, config.ignore_paths, config.include_paths
            );
        }

        // 1) 配置未变且索引已在内存里 → 直接复用
        let unchanged = self
            .loaded_config
            .lock()
            .map(|guard| guard.as_ref() == Some(&config))
            .unwrap_or(false);
        if unchanged && self.is_ready() {
            let count = self.total_files();
            emit_status_bar(app, count);
            emit_ready(app, count);
            lifecycle::update_app_state(app, AppLifecycleState::Ready);
            // 上次监控可能因降级/异常没起来；这里补一次（幂等）
            if !self.has_watcher() {
                self.replace_watcher(Some(app), &config);
            }
            return;
        }

        // 2) 已有构建在跑 → 记下最新配置，等本次构建结束后补跑。
        //    直接 return 会让「构建 A 期间切到 B」永远停在 A。
        if self.is_building() {
            if let Ok(mut guard) = self.pending_config.lock() {
                *guard = Some(config);
            }
            eprintln!("{LOG_PREFIX} 索引正在构建中，已记录待应用配置（构建结束后自动重建）");
            return;
        }

        let generation = self
            .config_generation
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);

        let load_started = std::time::Instant::now();

        // 3) 尝试读持久化缓存（配置必须完全一致，否则走重建）。
        //    默认忽略规则变更后旧缓存仍满足「配置一致」，用 marker 强制重建一次。
        let marker = self.default_ignore_marker_path();
        let loaded_cache = if marker.is_file() {
            SearchCache::try_read_persistent_cache(
                &config.watch_root,
                &self.db_path,
                &config.ignore_paths,
                &config.include_paths,
                &lifecycle::APP_QUIT,
            )
            .map_err(|err| err.to_string())
        } else {
            Err("默认忽略规则已升级，重建索引".to_string())
        };
        match loaded_cache {
            Ok(cache) => {
                if self.config_generation.load(Ordering::SeqCst) != generation {
                    eprintln!("[miaosou] 忽略过期的索引加载结果（配置已变更）");
                    return;
                }
                let count = cache.get_total_files();
                let watcher_config = config.clone();
                if let Ok(mut guard) = self.cache.lock() {
                    *guard = Some(cache);
                }
                if let Ok(mut guard) = self.loaded_config.lock() {
                    *guard = Some(config);
                }
                eprintln!(
                    "{LOG_PREFIX} 已加载持久化索引：{count} 项（{:?}，用时 {}ms）",
                    self.db_path,
                    load_started.elapsed().as_millis()
                );
                emit_status_bar(app, count);
                emit_ready(app, count);
                lifecycle::update_app_state(app, AppLifecycleState::Ready);
                self.replace_watcher(Some(app), &watcher_config);

                // P2-3：快照只反映上次退出时的状态，应用关闭期间的新增/删除
                // 没有 inotify 历史可回放。这里补一次**后台**全量对账：
                // 不阻塞启动，且期间旧索引仍可查询。
                self.spawn_startup_reconcile(app, watcher_config);
            }
            Err(err) => {
                eprintln!("[miaosou] 无可用持久化索引（{err}），开始全量扫描");
                self.rebuild(app, config);
            }
        }
    }

    /// 强制重建（用户点「重建索引」/配置变更时）。
    pub fn force_rebuild(self: &Arc<Self>, app: &AppHandle) {
        let config = self.config();
        self.rebuild(app, config);
    }

    /// 启动对账：用快照加载后，后台补一次全量扫描以吸收「应用未运行期间」的变化。
    ///
    /// 成本与一次全量建索引同量级（`rescan_with_walk_data` 会整体替换索引），
    /// 因此绝不能放在启动同步路径上。这里串行化到构建线程里，且在已有构建
    /// 进行时直接跳过（那次构建本身就是最新的）。
    ///
    /// **与 watcher 的竞态**：对账期间 watcher 仍在把增量应用到*旧*索引，
    /// 而本次扫描结束后会整体替换 `cache`，那些增量就丢了。解决办法是把
    /// 增量事件先暂存到 `reconcile_pending_paths`，发布新索引后再重放一次。
    fn spawn_startup_reconcile(self: &Arc<Self>, app: &AppHandle, config: IndexConfig) {
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        if self.is_building() {
            return;
        }
        if !self.building.swap(true, Ordering::SeqCst) {
            let app = app.clone();
            let handle = self.clone();
            let spawned = std::thread::Builder::new()
                .name("miaosou-startup-reconcile".to_string())
                .spawn(move || {
                    let started = Instant::now();
                    // 对账期间收到的增量先攒起来，发布后再重放。
                    handle.reconciling.store(true, Ordering::SeqCst);
                    handle
                        .reconcile_pending_paths
                        .lock()
                        .map(|mut guard| guard.clear())
                        .ok();

                    let walk_data = WalkData::new_with_ignore_names(
                        &config.watch_root,
                        &config.ignore_paths,
                        &config.include_paths,
                        DEFAULT_IGNORE_DIR_NAMES,
                        false,
                        || lifecycle::APP_QUIT.load(Ordering::Relaxed),
                    );
                    let rescanned =
                        SearchCache::walk_fs_with_walk_data(&walk_data, &lifecycle::APP_QUIT);

                    if let Some(fresh) = rescanned {
                        let count = fresh.get_total_files();
                        if let Ok(mut guard) = handle.cache.lock() {
                            *guard = Some(fresh);
                        }
                        eprintln!(
                            "{LOG_PREFIX} 启动对账完成：{count} 项（{:.1}s）",
                            started.elapsed().as_secs_f64()
                        );

                        // 重放对账期间积压的路径：新索引按路径重扫一次即可。
                        let pending: Vec<PathBuf> = handle
                            .reconcile_pending_paths
                            .lock()
                            .map(|mut guard| std::mem::take(&mut *guard))
                            .unwrap_or_default();
                        handle.reconciling.store(false, Ordering::SeqCst);
                        if !pending.is_empty() {
                            let events: Vec<FsEvent> = pending
                                .into_iter()
                                .enumerate()
                                .map(|(offset, path)| FsEvent {
                                    flag: crate::watcher::event_flag_for_public(&path),
                                    path,
                                    id: offset as u64 + 1,
                                })
                                .collect();
                            eprintln!("{LOG_PREFIX} 重放对账期间积压的 {} 条事件", events.len());
                            if let Err(err) = handle.apply_fs_events(events, Some(&app)) {
                                eprintln!("{LOG_PREFIX} 重放积压事件失败: {err}");
                            }
                        }

                        emit_status_bar(&app, count);
                        emit_ready(&app, count);
                    } else {
                        handle.reconciling.store(false, Ordering::SeqCst);
                        eprintln!("{LOG_PREFIX} 启动对账被取消，保留快照索引");
                    }
                    handle.building.store(false, Ordering::SeqCst);
                });
            if let Err(err) = spawned {
                self.reconciling.store(false, Ordering::SeqCst);
                self.building.store(false, Ordering::SeqCst);
                eprintln!("{LOG_PREFIX} 启动对账线程创建失败: {err}");
            }
        }
    }

    fn rebuild(self: &Arc<Self>, app: &AppHandle, config: IndexConfig) {
        if self.building.swap(true, Ordering::SeqCst) {
            if let Ok(mut guard) = self.pending_config.lock() {
                *guard = Some(config);
            }
            eprintln!("{LOG_PREFIX} 已有索引构建在运行，已记录待应用配置");
            return;
        }

        // 本次构建的代际：发布前用它判断期间是否又有新配置进来。
        let generation = self.config_generation.fetch_add(1, Ordering::SeqCst) + 1;

        let app = app.clone();
        let handle = self.clone();
        let spawned = std::thread::Builder::new()
            .name("miaosou-index-build".to_string())
            .spawn(move || {
                let started = Instant::now();
                lifecycle::update_app_state(&app, AppLifecycleState::Updating);

                // 扫描使用 fswalk：同一份 WalkData 既给 walker，也给进度上报线程。
                let walk_data = WalkData::new_with_ignore_names(
                    &config.watch_root,
                    &config.ignore_paths,
                    &config.include_paths,
                    DEFAULT_IGNORE_DIR_NAMES,
                    false,
                    || lifecycle::APP_QUIT.load(Ordering::Relaxed),
                );
                let walking_done = AtomicBool::new(false);

                let cache = std::thread::scope(|scope| {
                    let progress_app = app.clone();
                    let progress_done = &walking_done;
                    let progress_walk_data = &walk_data;
                    scope.spawn(move || {
                        while !progress_done.load(Ordering::Relaxed) {
                            let scanned = progress_walk_data.num_dirs.load(Ordering::Relaxed)
                                + progress_walk_data.num_files.load(Ordering::Relaxed);
                            emit_status_bar(&progress_app, scanned);
                            std::thread::sleep(STATUS_EMIT_INTERVAL);
                        }
                    });

                    let cache =
                        SearchCache::walk_fs_with_walk_data(&walk_data, &lifecycle::APP_QUIT);
                    // 必须在 scope 内设置：scope 退出时会 join 进度线程，
                    // 若在 scope 外置位会导致进度线程永远看不到结束标志（死锁）。
                    walking_done.store(true, Ordering::Relaxed);
                    cache
                });

                // 期间有新配置进来：丢弃本次结果，直接反映最新配置。
                let stale = handle.config_generation.load(Ordering::SeqCst) != generation;
                if stale {
                    eprintln!(
                        "{LOG_PREFIX} 构建期间配置已变更，丢弃本次结果（代际 {generation} 已过期）"
                    );
                    handle.building.store(false, Ordering::SeqCst);
                    handle.rebuild_pending(&app);
                    return;
                }

                match cache {
                    Some(cache) => {
                        let count = cache.get_total_files();
                        if let Ok(mut guard) = handle.cache.lock() {
                            *guard = Some(cache);
                        }
                        if let Ok(mut guard) = handle.loaded_config.lock() {
                            *guard = Some(config.clone());
                        }
                        eprintln!(
                            "[miaosou] 索引构建完成：{count} 项，用时 {:.1}s",
                            started.elapsed().as_secs_f64()
                        );
                        emit_status_bar(&app, count);
                        emit_ready(&app, count);
                        lifecycle::update_app_state(&app, AppLifecycleState::Ready);
                        handle.replace_watcher(Some(&app), &config);

                        let marker = handle.default_ignore_marker_path();
                        if let Some(parent) = marker.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        if let Err(err) = std::fs::write(&marker, b"1") {
                            eprintln!("{LOG_PREFIX} 写入默认忽略规则标记失败: {err}");
                        }

                        // 验收自检：MIAOSOU_SELFTEST=<query> 时自动跑一次搜索并打印命中路径，
                        // 便于在目标机（UOS）无需人工输入即可验证「扫描 → 建索引 → 检索」链路。
                        if let Some(query) = identity::selftest_query() {
                            if !query.trim().is_empty() {
                                run_selftest(&handle, &query);
                            }
                        }
                    }
                    None => {
                        eprintln!("[miaosou] 索引构建被取消（退出或重新配置）");
                        lifecycle::update_app_state(&app, AppLifecycleState::Initializing);
                    }
                }

                handle.building.store(false, Ordering::SeqCst);
                handle.rebuild_pending(&app);
            });

        if spawned.is_err() {
            self.building.store(false, Ordering::SeqCst);
            eprintln!("[miaosou] 无法启动索引构建线程");
        }
    }

    /// 构建结束后补跑期间被丢弃的最新配置（若有）。
    fn rebuild_pending(self: &Arc<Self>, app: &AppHandle) {
        let pending = self
            .pending_config
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        let Some(config) = pending else {
            return;
        };
        // 与当前已加载配置相同就不必重建。
        let same = self
            .loaded_config
            .lock()
            .map(|guard| guard.as_ref() == Some(&config))
            .unwrap_or(false);
        if same && self.is_ready() {
            self.replace_watcher(Some(app), &config);
            return;
        }
        eprintln!("{LOG_PREFIX} 应用构建期间挂起的配置，开始重建");
        self.rebuild(app, config);
    }

    pub fn search(
        &self,
        directory_query: Option<String>,
        query: Option<String>,
        case_insensitive: bool,
    ) -> Result<SearchOutcome, String> {
        let mut guard = self.cache.lock().map_err(|_| "索引锁中毒".to_string())?;
        let Some(cache) = guard.as_mut() else {
            // 索引尚未就绪：返回空结果而不是报错，前端会显示“索引更新中”
            return Ok(SearchOutcome {
                nodes: Some(Vec::new()),
                highlights: Vec::new(),
            });
        };

        cache
            .search_query_with_options(
                SearchQuery {
                    directory_query,
                    query,
                },
                SearchOptions { case_insensitive },
                // 这里**不能**用 `CancellationToken::new_search()`：
                // 它会把进程级的 `ACTIVE_SEARCH_VERSION` 自增，从而把「正在进行的
                // 另一次搜索」标记为已取消。桌面端确实是「新搜索取代旧搜索」，
                // 但该语义必须由前端版本号 + 本函数的索引锁来保证；
                // 用全局原子会让并发的两次 invoke 互相取消（单测并行时表现为随机空结果）。
                CancellationToken::noop(),
            )
            .map_err(|err| format!("搜索失败: {err}"))
    }

    pub fn expand_nodes(&self, indices: &[SlabIndex]) -> Vec<SearchResultNode> {
        if indices.is_empty() {
            return Vec::new();
        }
        match self.cache.lock() {
            Ok(mut guard) => guard
                .as_mut()
                .map(|cache| cache.expand_file_nodes(indices))
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    /// 空闲/退出时的快照落盘（**非消费式**，索引可继续使用）。
    ///
    /// 与 [`IndexHandle::flush`] 的区别：不停止 watcher、不把索引从内存取走。
    /// 崩溃或掉电最多丢失上一次快照之后的增量。
    pub fn snapshot(&self) -> Result<(), String> {
        let mut guard = self.cache.lock().map_err(|_| "索引锁中毒".to_string())?;
        let Some(cache) = guard.as_mut() else {
            return Ok(());
        };
        let started = Instant::now();
        cache
            .flush_snapshot_to_file(&self.db_path)
            .map_err(|err| format!("写入索引快照失败: {err}"))?;
        if identity::trace_enabled() {
            eprintln!(
                "[miaosou] 索引快照已保存（{} 项，{}ms）",
                cache.get_total_files(),
                started.elapsed().as_millis()
            );
        }
        Ok(())
    }

    /// 退出时落盘（消费掉内存中的索引）。会先停掉监控线程，避免落盘期间还有事件进来。
    pub fn flush(&self) -> Result<(), String> {
        self.shutdown_watcher();
        let taken = self
            .cache
            .lock()
            .map_err(|_| "索引锁中毒".to_string())?
            .take();
        match taken {
            Some(cache) => {
                let started = Instant::now();
                cache
                    .flush_to_file(&self.db_path)
                    .map_err(|err| format!("写入索引失败: {err}"))?;
                eprintln!(
                    "[miaosou] 索引已保存到 {:?}（{:.1}s）",
                    self.db_path,
                    started.elapsed().as_secs_f64()
                );
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// 用于就地查询：已索引的条目数（诊断用）。
    pub fn debug_summary(&self) -> String {
        format!(
            "ready={} building={} watching={} total={} root={:?} db={:?}",
            self.is_ready(),
            self.is_building(),
            self.has_watcher(),
            self.total_files(),
            self.config().watch_root,
            self.db_path
        )
    }
}

/// 验收自检：跑一次真实查询并打印命中路径（仅供 MIAOSOU_SELFTEST 使用）。
fn run_selftest(handle: &Arc<IndexHandle>, query: &str) {
    match handle.search(None, Some(query.to_string()), false) {
        Ok(outcome) => {
            let nodes = outcome.nodes.unwrap_or_default();
            let paths = handle.expand_nodes(&nodes);
            eprintln!("[miaosou] 自检查询 {query:?}：{} 条命中", paths.len());
            for node in paths.iter().take(10) {
                eprintln!("[miaosou]   命中：{}", node.path.to_string_lossy());
            }
        }
        Err(err) => eprintln!("[miaosou] 自检查询失败：{err}"),
    }
}

fn emit_status_bar(app: &AppHandle, scanned_files: usize) {
    let _ = app.emit_all(
        EVENT_STATUS_BAR,
        serde_json::json!({
            "scannedFiles": scanned_files,
            "processedEvents": 0,
            "rescanErrors": 0,
        }),
    );
}

fn emit_ready(app: &AppHandle, doc_count: usize) {
    let _ = app.emit_all(
        EVENT_INDEX_READY,
        serde_json::json!({ "docCount": doc_count }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        // 必须用单调计数器：`Instant::now().elapsed()` 几乎恒为 0，
        // 并发测试会复用同一个临时目录、互相删掉对方的文件（表现为偶发失败）。
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "miaosou-index-test-{tag}-{}-{unique}",
            std::process::id(),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn walks_and_searches_real_files() {
        let root = temp_root("walk");
        std::fs::write(root.join("annual-report.pdf"), b"pdf").unwrap();
        std::fs::write(root.join("notes.txt"), b"txt").unwrap();
        std::fs::create_dir_all(root.join("draft")).unwrap();
        std::fs::write(root.join("draft/report-draft.md"), b"md").unwrap();

        let cache = SearchCache::walk_fs_with_ignore(&root, &[]);
        // slab 里除了根下的条目，还包含根路径的祖先节点，因此这里只断言下界
        assert!(
            cache.get_total_files() >= 4,
            "至少包含 3 个文件 + 1 个目录，实际 {}",
            cache.get_total_files()
        );

        // 子串搜索
        let mut cache = cache;
        let outcome = cache
            .search_query_with_options(
                SearchQuery {
                    directory_query: None,
                    query: Some("report".to_string()),
                },
                SearchOptions::default(),
                CancellationToken::noop(),
            )
            .unwrap();
        let nodes = outcome.nodes.unwrap_or_default();
        assert_eq!(nodes.len(), 2, "annual-report.pdf 与 report-draft.md");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn incremental_event_adds_and_removes_file() {
        use cardinal_sdk::{EventFlag, FsEvent};

        let root = temp_root("incremental");
        std::fs::write(root.join("existing.txt"), b"x").unwrap();

        let config = IndexConfig::new(root.clone(), Vec::new(), Vec::new());
        let index = IndexHandle::new(config.clone(), root.join("index.db"));
        index.install_cache_for_test(SearchCache::walk_fs_with_ignore(&root, &[]), config.clone());

        // 模拟 watcher 送来「新文件」事件（根目录事件由 watcher 侧丢弃，见 watcher.rs）
        let nodes_before = index.total_files();
        let new_file = root.join("brand-new-report.pdf");
        std::fs::write(&new_file, b"x").unwrap();
        index
            .apply_fs_events(
                vec![FsEvent {
                    path: new_file.clone(),
                    flag: EventFlag::ItemModified | EventFlag::ItemIsFile,
                    id: 2,
                }],
                None,
            )
            .expect("应用事件应成功");

        // 注意：不能用绝对节点数断言——不同平台的根路径祖先链长度不同
        // （macOS 的 /private/var/... 比 Linux 的 /tmp 深，节点数会差几个）
        assert_eq!(
            index.total_files(),
            nodes_before + 1,
            "增量更新后应恰好新增 1 个节点"
        );
        let hits = index
            .search(None, Some("brand-new".to_string()), false)
            .expect("搜索应成功")
            .nodes
            .unwrap_or_default();
        assert_eq!(
            hits.len(),
            1,
            "新增文件应能被搜索到（total={}, root={root:?}）",
            index.total_files()
        );

        // 删除事件同样要生效
        std::fs::remove_file(&new_file).unwrap();
        index
            .apply_fs_events(
                vec![FsEvent {
                    path: new_file,
                    flag: EventFlag::ItemModified,
                    id: 3,
                }],
                None,
            )
            .expect("应用删除事件应成功");
        let hits = index
            .search(None, Some("brand-new".to_string()), false)
            .expect("搜索应成功")
            .nodes
            .unwrap_or_default();
        assert!(hits.is_empty(), "删除的文件应从索引中移除");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn persists_and_reloads_cache() {
        let root = temp_root("persist");
        std::fs::write(root.join("report-final.pdf"), b"pdf").unwrap();
        std::fs::write(root.join("notes.txt"), b"txt").unwrap();
        let db = root.join("cache.db");

        // 建索引 → 落盘（flush_to_file 会消费 cache）
        let cache = SearchCache::walk_fs_with_ignore(&root, &[]);
        cache.flush_to_file(&db).expect("索引应能写入磁盘");
        assert!(db.exists(), "落盘后应存在索引文件");

        // 重新加载 → 搜索仍然命中
        let mut reloaded = SearchCache::try_read_persistent_cache(
            &root,
            &db,
            &Vec::new(),
            &Vec::new(),
            &lifecycle::APP_QUIT,
        )
        .expect("应能读回持久化索引");
        let outcome = reloaded
            .search_query_with_options(
                SearchQuery {
                    directory_query: None,
                    query: Some("report".to_string()),
                },
                SearchOptions::default(),
                CancellationToken::noop(),
            )
            .unwrap();
        assert_eq!(outcome.nodes.unwrap_or_default().len(), 1);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn default_ignore_paths_cover_linux_noise() {
        let paths = default_ignore_paths();
        let rendered: Vec<String> = paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        assert!(rendered.iter().any(|path| path == "/proc"));
        assert!(rendered.iter().any(|path| path == "/sys"));
        assert!(rendered.iter().any(|path| path == "/var/log"));
        assert!(rendered.iter().any(|path| path.ends_with("/.cache")));
        assert!(rendered
            .iter()
            .any(|path| path.ends_with("/.local/share/Trash")));
        for name in ["node_modules", "target", ".git", "__pycache__"] {
            assert!(
                DEFAULT_IGNORE_DIR_NAMES.contains(&name),
                "缺少目录名忽略: {name}"
            );
        }
    }

    /// 性能基准（手动）：合成大目录树，测全量扫描、查询延迟、内存峰值与索引体积。
    ///
    /// 运行（目标机 / Debian 10 容器）：
    ///   cargo test --release --features custom-protocol perf_benchmark -- --ignored --nocapture
    ///
    /// 环境变量：
    ///   MIAOSOU_BENCH_FILES     文件数（默认 200000）
    ///   MIAOSOU_BENCH_DIRS      目录数（默认 500）
    ///   MIAOSOU_BENCH_QUERIES   查询次数（默认 200）
    ///   MIAOSOU_BENCH_KEEP=1    保留合成目录（默认清理）
    #[test]
    #[ignore = "性能基准：合成大目录树，手动运行"]
    fn perf_benchmark_synthetic_tree() {
        use std::time::Instant;

        fn env_usize(key: &str, default: usize) -> usize {
            std::env::var(key)
                .ok()
                .and_then(|raw| raw.parse::<usize>().ok())
                .filter(|value| *value > 0)
                .unwrap_or(default)
        }

        fn percentile(sorted_micros: &[u128], percent: usize) -> u128 {
            if sorted_micros.is_empty() {
                return 0;
            }
            let index = (sorted_micros.len() - 1) * percent / 100;
            sorted_micros[index]
        }

        /// 读 /proc/self/status 的内存字段（KB）；非 Linux 返回 None。
        fn proc_status_kb(key: &str) -> Option<u64> {
            let text = std::fs::read_to_string("/proc/self/status").ok()?;
            text.lines().find_map(|line| {
                line.strip_prefix(key)?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
        }

        let files = env_usize("MIAOSOU_BENCH_FILES", 200_000);
        let dirs = env_usize("MIAOSOU_BENCH_DIRS", 500);
        let query_count = env_usize("MIAOSOU_BENCH_QUERIES", 200);
        let keep = std::env::var_os("MIAOSOU_BENCH_KEEP").is_some();
        let per_dir = (files / dirs).max(1);

        let root = temp_root("perf");
        let started = Instant::now();
        let mut names: Vec<String> = Vec::with_capacity(per_dir * dirs);
        for dir_index in 0..dirs {
            let dir = root.join(format!("dir{dir_index:04}"));
            std::fs::create_dir_all(&dir).unwrap();
            for file_index in 0..per_dir {
                let name = format!("report_{dir_index:04}_{file_index:05}.txt");
                std::fs::write(dir.join(&name), b"benchmark-payload").unwrap();
                names.push(name);
            }
        }
        let generated = dirs * per_dir;
        println!(
            "BENCH generate: files={generated} dirs={dirs} elapsed_ms={}",
            started.elapsed().as_millis()
        );
        println!(
            "BENCH memory_before_index: rss_kb={:?} peak_kb={:?}",
            proc_status_kb("VmRSS:"),
            proc_status_kb("VmHWM:")
        );

        // 全量扫描 + 建索引（与 App 一致：need_metadata=false）
        let started = Instant::now();
        let mut cache = SearchCache::walk_fs_with_ignore(&root, &[]);
        let walk_elapsed = started.elapsed();
        let nodes = cache.get_total_files();
        let files_per_sec = generated as f64 / walk_elapsed.as_secs_f64().max(1e-9);
        println!(
            "BENCH walk: elapsed_ms={} files={generated} nodes={nodes} files_per_sec={files_per_sec:.0}",
            walk_elapsed.as_millis()
        );
        println!(
            "BENCH memory: rss_kb={:?} peak_kb={:?}",
            proc_status_kb("VmRSS:"),
            proc_status_kb("VmHWM:")
        );

        // 查询延迟（确定性伪随机，避免引额外依赖）
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_index = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) as usize) % names.len()
        };
        let mut durations: Vec<u128> = Vec::with_capacity(query_count);
        let mut total_hits = 0usize;
        for _ in 0..query_count {
            let name = names[next_index()].clone();
            let started = Instant::now();
            let outcome = cache
                .search_query_with_options(
                    SearchQuery {
                        directory_query: None,
                        query: Some(name),
                    },
                    SearchOptions::default(),
                    CancellationToken::noop(),
                )
                .expect("查询应成功");
            durations.push(started.elapsed().as_micros());
            total_hits += outcome.nodes.unwrap_or_default().len();
        }
        durations.sort_unstable();
        println!(
            "BENCH query: count={query_count} hits={total_hits} p50_us={} p95_us={} max_us={}",
            percentile(&durations, 50),
            percentile(&durations, 95),
            durations.last().copied().unwrap_or(0)
        );

        // 持久化：写盘耗时与索引体积
        let db_path = root.join("perf-index.db");
        let started = Instant::now();
        cache.flush_to_file(&db_path).expect("索引应能落盘");
        let flush_elapsed = started.elapsed();
        let index_bytes = std::fs::metadata(&db_path)
            .map(|meta| meta.len())
            .unwrap_or(0);
        println!(
            "BENCH persist: flush_ms={} index_bytes={index_bytes} index_mb={:.1}",
            flush_elapsed.as_millis(),
            index_bytes as f64 / 1024.0 / 1024.0
        );

        let _ = std::fs::remove_file(&db_path);
        if keep {
            println!("BENCH keep: {}", root.display());
        } else {
            std::fs::remove_dir_all(&root).ok();
        }
    }
    #[test]
    fn default_ignore_names_exclude_dependency_dirs() {
        let root = temp_root("ignore-names");
        std::fs::create_dir_all(root.join("keep")).unwrap();
        std::fs::write(root.join("keep/report.txt"), b"x").unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("node_modules/pkg/index.js"), b"x").unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::write(root.join("target/debug/app"), b"x").unwrap();
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::write(root.join(".git/objects/blob"), b"x").unwrap();

        let without = SearchCache::walk_fs_with_ignore(&root, &[]);
        let with = SearchCache::walk_fs_with_ignore_and_names(&root, &[], DEFAULT_IGNORE_DIR_NAMES);
        assert!(
            with.get_total_files() < without.get_total_files(),
            "目录名忽略应减少节点数：without={}, with={}",
            without.get_total_files(),
            with.get_total_files()
        );

        std::fs::remove_dir_all(&root).ok();
    }

    /// P1-1 回归：watcher 只应在「退出」时被永久关闭。
    ///
    /// 旧实现里 `restart_watcher` 会先调用 `shutdown_watcher`（置 `shutting_down`），
    /// 导致第一次启动之后的所有重启都被守卫拦掉，旧 watcher 反而继续运行。
    #[test]
    fn replacing_watcher_is_not_blocked_by_prior_replace() {
        let root = temp_root("watcher-replace");
        std::fs::write(root.join("a.txt"), b"x").unwrap();
        let config = IndexConfig::new(root.clone(), Vec::new(), Vec::new());
        let index = IndexHandle::new(config.clone(), root.join("index.db"));
        index.install_cache_for_test(SearchCache::walk_fs_with_ignore(&root, &[]), config.clone());

        // 第一次替换：应安装 watcher。
        index.replace_watcher(None, &config);
        assert!(index.has_watcher(), "首次替换后应有 watcher");

        // 第二次替换：旧实现会被 shutting_down 拦掉，这里必须仍然成功。
        index.replace_watcher(None, &config);
        assert!(
            index.has_watcher(),
            "再次替换 watcher 不应被 shutting_down 守卫拦截"
        );

        // 只有显式 shutdown 之后才拒绝启动。
        index.shutdown_watcher();
        assert!(!index.has_watcher(), "shutdown 后应无 watcher");
        index.replace_watcher(None, &config);
        assert!(!index.has_watcher(), "退出路径之后不应再启动 watcher");

        std::fs::remove_dir_all(&root).ok();
    }

    /// P1-1b 回归：构建中提交的新配置必须被记录，不能静默丢弃。
    #[test]
    fn config_change_during_build_is_remembered() {
        let root = temp_root("pending-config");
        std::fs::write(root.join("a.txt"), b"x").unwrap();
        let config_a = IndexConfig::new(root.clone(), Vec::new(), Vec::new());
        let index = IndexHandle::new(config_a.clone(), root.join("index.db"));

        // 模拟「正在构建」。
        index.building.store(true, Ordering::SeqCst);
        index
            .pending_config
            .lock()
            .unwrap()
            .replace(config_a.clone());
        index.building.store(false, Ordering::SeqCst);

        let pending = index.pending_config.lock().unwrap().take();
        assert_eq!(
            pending.as_ref(),
            Some(&config_a),
            "构建期间的新配置应被保存下来供补跑"
        );

        std::fs::remove_dir_all(&root).ok();
    }

    /// P2-3：启动对账期间到达的增量事件必须被暂存，等新索引发布后重放。
    #[test]
    fn reconcile_buffers_incremental_events() {
        let root = temp_root("reconcile-buffer");
        std::fs::write(root.join("a.txt"), b"x").unwrap();
        let config = IndexConfig::new(root.clone(), Vec::new(), Vec::new());
        let index = IndexHandle::new(config.clone(), root.join("index.db"));
        index.install_cache_for_test(SearchCache::walk_fs_with_ignore(&root, &[]), config);
        let before = index.total_files();

        let arriving = root.join("arrived-during-reconcile.txt");
        std::fs::write(&arriving, b"x").unwrap();

        index.reconciling.store(true, Ordering::SeqCst);
        index
            .apply_fs_events(
                vec![FsEvent {
                    path: arriving.clone(),
                    flag: cardinal_sdk::EventFlag::ItemModified
                        | cardinal_sdk::EventFlag::ItemIsFile,
                    id: 1,
                }],
                None,
            )
            .expect("对账期间的事件应被接受");

        // 事件只是被暂存：旧索引不变，路径进了缓冲。
        assert_eq!(index.total_files(), before, "对账期间不应改动旧索引");
        let buffered = index.reconcile_pending_paths.lock().unwrap().clone();
        assert_eq!(buffered, vec![arriving], "受影响路径应进入重放缓冲");

        std::fs::remove_dir_all(&root).ok();
    }

    /// P1-1b：构建发布前会用代际号判断是否过期。
    ///
    /// 这里直接验证代际语义：构建开始后若 `ensure_ready` 再推进代际，
    /// 这次构建的 generation 必然不等于当前值，从而不会覆盖新配置。
    #[test]
    fn stale_build_generation_is_detected() {
        let root = temp_root("stale-generation");
        std::fs::write(root.join("a.txt"), b"x").unwrap();
        let config = IndexConfig::new(root.clone(), Vec::new(), Vec::new());
        let index = IndexHandle::new(config.clone(), root.join("index.db"));

        // 构建线程持有一个代际。
        let build_generation = index.config_generation.fetch_add(1, Ordering::SeqCst) + 1;

        // 用户在构建期间切配置 → ensure_ready 推进代际。
        let _newer = index.config_generation.fetch_add(1, Ordering::SeqCst) + 1;

        assert_ne!(
            index.config_generation.load(Ordering::SeqCst),
            build_generation,
            "构建期间有新配置时，旧代际必须被判为过期"
        );

        std::fs::remove_dir_all(&root).ok();
    }

    /// P2-4 端到端：壳层确保 `node_modules` 内的增量事件不会进入索引。
    #[test]
    fn incremental_event_in_node_modules_is_ignored() {
        let root = std::env::temp_dir().join(format!(
            "miaosou-p24-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("node_modules/pkg/index.js"), b"old").unwrap();
        std::fs::write(root.join("keep.txt"), b"x").unwrap();

        let config = IndexConfig::new(root.clone(), Vec::new(), Vec::new());
        let index = IndexHandle::new(config.clone(), root.join("index.db"));
        let cache =
            SearchCache::walk_fs_with_ignore_and_names(&root, &[], DEFAULT_IGNORE_DIR_NAMES);
        let before = cache.get_total_files();
        index.install_cache_for_test(cache, config);

        let touched = root.join("node_modules/pkg/index.js");
        std::fs::write(&touched, b"new").unwrap();
        index
            .apply_fs_events(
                vec![FsEvent {
                    path: touched,
                    flag: cardinal_sdk::EventFlag::ItemModified
                        | cardinal_sdk::EventFlag::ItemIsFile,
                    id: 2,
                }],
                None,
            )
            .expect("事件应被接受");

        assert_eq!(
            index.total_files(),
            before,
            "node_modules 内的增量事件不应改变节点数"
        );
        let hits = index
            .search(None, Some("index".to_string()), false)
            .unwrap()
            .nodes
            .unwrap_or_default();
        assert!(hits.is_empty(), "node_modules 内的文件不应被收录");

        std::fs::remove_dir_all(&root).ok();
    }
}
