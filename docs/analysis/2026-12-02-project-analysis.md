# 秒搜 / Miaosou 项目分析与工作流评估

- 日期：2026-12-02（2026-12-02 修订：问题已修复并验收，见第 9 节）
- 分析对象：`cardinal_xc` 仓库 `main` @ `2ac4b3b`（0.4.0）；修复提交基于同一基线
- 方法：阅读 README / CHANGELOG / TESTING / linux README / 设计文档 + 通读 Rust 与 TypeScript 源码 + 实际执行构建、测试、静态检查、解包 deb 验证
- 说明：第 1–8 节记录**分析当时的结论与证据**；第 9 节记录随后的修复与验收结果

> 阅读提示：第 5 节的问题描述保留了修复前的原始状态，便于对照「问题长什么样」；
> 每条末尾的 **状态** 行指向第 9 节的具体改动。

---

## 1. 项目目标

### 1.1 一句话定位

面向 **统信 UOS V20**（Debian 10 基座、x86_64）的本地文件搜索工具，提供 **Everything 风格查询语法**与中文子串匹配，毫秒级检索；Tauri v1 + Rust，完全离线运行；是上游 **Cardinal（MIT，macOS）** 的 Linux 移植版。

> 术语说明：README 写作「中文分词」，但代码中**没有分词器**。`cardinal-syntax` 按空白切分 term，`query-segmentation` 按 `/` 切路径段，`search-cache` 的 `NAME_POOL` 做的是子串/前缀/后缀/精确匹配。因此中文能命中是因为**整串子串匹配**，不是把中文切成词。本文统一用「中文子串匹配」。

### 1.2 产品目标（README 明示，代码可验证）

| 目标 | 落地证据 |
|---|---|
| 开箱即用、完全离线 | 无网络请求代码；索引/配置在 `~/.config/miaosou/`；deb 仅依赖 `libayatana-appindicator3-1`、`libwebkit2gtk-4.0-37`、`libgtk-3-0`（已解包 `linux/dist/miaosou_0.4.0_amd64.deb` 确认） |
| 保留 Everything 使用习惯 | `cardinal-syntax` 完整解析：AND/OR/NOT、括号、引号短语、通配符、`ext:` / `type:` / `size:` / `dm:` / `dc:` / `content:`，并带代价感知优化器 |
| 百万级文件仍毫秒级 | `fswalk` 并行扫描 + `search-cache` 内存索引；0.3.5 起大小写不敏感查询走小写名字池 + `memchr`，不再逐条编译 regex |
| 数据不出机器 | 无遥测/云依赖；CSP 收紧、`freezePrototype: true`、`withGlobalTauri: false`、allowlist 最小化（无 shell） |
| 可维护、可审计、可合并上游 | 内核 crate 保留上游名与索引格式（`LSF_VERSION = 6`）；品牌集中在 `identity.rs` |

### 1.3 明确的非目标

- 不做内置预览（统一 `dde-open` → `xdg-open` → `gio open`）
- 不做 `tag:` 标签过滤
- 不做文件拖出窗口
- 不升级 Tauri v2（目标机只有 webkit2gtk 4.0 / libsoup2）

### 1.4 工程目标

目标基线锁定 **glibc 2.28 + webkit2gtk 4.0**，因此发布物必须在 **Debian 10 容器**内构建；平台差异收口在 `linux/src-tauri/src/`，内核 crate 保持零 `cfg`。

---

## 2. 架构与代码地图

### 2.1 规模（`git ls-files` 统计）

| 部分 | 行数 |
|---|---:|
| 内核 crate 合计（**9 个**，不含 `linux/`） | 40,442 |
| ├ 根 workspace 成员（**8 个**） | 14,057 |
| └ `search-cache`（独立 workspace，不在根 workspace 内） | 26,385 |
| Linux 壳 Rust（`linux/src-tauri/src`） | 4,829 |
| 前端 TS/TSX（`linux/ui/src`） | 13,060 |
| 其中前端测试 | 6,202 |

> 「9 个内核 crate」与「40,442 行」都包含 `search-cache`；根 `Cargo.toml` 的 `members` 只有 8 个（见 P1-3）。

### 2.2 分层

```
┌─ linux/ui（React 18 + Vite 7 + i18next，15 种语言）
│    useFileSearch / useDataLoader / useRemoteSort / useVirtualList
├─ linux/src-tauri（Tauri v1 壳，独立 workspace，edition 2021）
│    main.rs 装配 · commands.rs（22 个 IPC）· index.rs 索引句柄
│    watcher.rs inotify · icons.rs · reveal.rs · clipboard.rs
│    single_instance.rs · native_ui.rs · window_state.rs
└─ 内核 workspace（8 个 vendored crate，edition 2024）
     cardinal-syntax  →  fswalk  →  search-cache  ←  namepool / slab-mmap
                                     ↑ query-segmentation / search-cancel / cardinal-sdk
```

### 2.3 关键设计取舍（代码中可验证）

| 取舍 | 理由 | 位置 |
|---|---|---|
| Tauri v1 而非 v2 | UOS V20 只有 webkit2gtk 4.0 | `linux/src-tauri/Cargo.toml` |
| 壳用 edition 2021 | v1 build script 依赖的 `cargo_toml 0.15` 不认 edition 2024 | 同上（注释明确） |
| inotify **非递归**逐目录 watch | `RecursiveMode::Recursive` 会把 `~/.cache`、`node_modules` 也挂上，打爆 8192 额度 | `watcher.rs:1-30` 头注释 |
| 预算 = 上限 80%，广度优先覆盖 | 额度不足时保留浅层实时性，其余交周期对账 | `watcher.rs:144-150`、`install_initial_watches` |
| 事件 300ms 静默去抖、单批 >2000 路径改全量重建 | `git clone`/解压会产生上万事件 | `watcher.rs:54-58` |
| 索引放 `Mutex<Option<SearchCache>>` | 相比上游「后台线程 + mpsc」更简单，构建期间旧索引仍可查 | `index.rs:1-15` 头注释 |
| 窗口状态自实现 | v1 无官方 window-state 插件，按 v2 插件格式落盘 | `window_state.rs:1-15` |
| 数据目录与 identifier 解耦 | 换 identifier 不应搬动用户数据 | `paths.rs:1-10` |

---

## 3. 运行工作流

### 3.1 启动

```
main()
 ├─ single_instance::acquire()        // 第二实例：连 socket 发 SHOW 后退出，不起 Tauri
 ├─ configure_index_threads()         // rayon 默认 min(4, cores-1)，MIAOSOU_INDEX_THREADS 可调
 └─ tauri::Builder
     ├─ setup: attach 单实例 → 建托盘(TrayState) → migrate 旧配置目录
     │         → manage(IndexHandle) → 恢复窗口几何并 show → 注册 Ctrl+Shift+Space
     └─ 前端挂载 → invoke('frontend_ready')
          → useAppPreferences effect → invoke('start_logic')  [async + spawn_blocking]
              → 读持久化索引（zstd + postcard）成功 → 直接 Ready
              → 失败 → 后台线程 fswalk 全量扫描 → 重建 → Ready
          → restart_watcher()
          → emit status_bar_update / index_ready / app_lifecycle_state
```

### 3.2 查询

```
输入 → 300ms 防抖（constants: SEARCH_DEBOUNCE_MS）
→ invoke('search', { query, directoryQuery, options.caseInsensitive })
→ spawn_blocking：锁 Mutex<Option<SearchCache>>
→ cardinal-syntax 解析 + optimize（filter 后置）
→ 字面量走 NAME_POOL 子串/前缀/后缀/精确（不敏感模式用 memchr 扫小写名）
→ 通配符/正则走 regex
→ 返回 Vec<SlabIndex>
→ 前端只对可视窗口 invoke('get_nodes_info') 取路径/元数据/图标（懒加载）
→ 大结果集排序下推：invoke('get_sorted_view')
   （仅当结果数 ≤ `DEFAULT_SORTABLE_RESULT_THRESHOLD = 20000`，`useRemoteSort.ts:7,74`；超过则禁用排序按钮）
```

空查询（两个输入框都为空）：`search_query_with_options` 直接返回 `search_empty()`，即**全量索引**（`search-cache/src/cache.rs:340-342`）。

### 3.3 实时索引

```
notify 8.2.2 (inotify) → 逐目录 NonRecursive watch
→ 300ms 去抖 → HashSet<PathBuf> → 新目录补挂 watch（含已有子树）
→ FsEvent{path, flag=ItemModified|ItemIsFile/ItemIsDir, id}
→ IndexHandle::apply_fs_events → SearchCache::handle_fs_events
     · 路径不存在 → remove_node_path（子树整体移除）
     · 存在 → scan_path_recursive（递归重扫）
     · 根路径事件 → Err(Rescan) → force_rebuild
→ 部分覆盖时每 300s（MIAOSOU_RESCAN_INTERVAL_SECS）全量对账
```

### 3.4 退出

`ExitRequested` → 保存窗口几何 → `flush()`（停 watcher + 索引落盘）→ `handle.exit(0)` → `Exit` 再兜底一次。落盘为**消费式**（`take()` 内存索引）。

---

## 4. 开发 / 验证 / 发布工作流

### 4.1 三层构建单元

| 单元 | 目录 | 工具链 | 命令 |
|---|---|---|---|
| 内核 crates | 仓库根 | `nightly-2025-12-11` | `cargo test --workspace` |
| 索引内核（**独立**） | `search-cache/` | 同上 | `cd search-cache && cargo test` |
| Linux 壳 | `linux/src-tauri/` | 同上（edition 2021） | `cargo test --features custom-protocol` |
| 前端 | `linux/ui/` | Node 20（`.nvmrc` 实测 v22 亦可） | `npm test` / `npm run build` |

### 4.2 CI 三个工作流

| 工作流 | 覆盖 |
|---|---|
| `rust-ci.yml` | 根 workspace fmt/clippy/check/test（Ubuntu）· Linux 壳 fmt/clippy/test/ignored 事件流 · `search-cache` 大语料 criterion bench（push main 或 `perf:` PR） |
| `frontend-ci.yml` | Prettier / ESLint / `tsc --noEmit` / vitest / `vite build` |
| `codeql.yml` | JavaScript/TypeScript 静态扫描 |

### 4.3 发布（手工本地流程）

**注意**：下面必须从仓库根执行，且前端构建要放进子 shell，否则 `cd` 会改变后续相对路径。deb 产物落在 Docker 命名卷 `${BUILD_VOLUME}:/build` 里，**脚本不会复制回宿主机**，必须显式导出（`build-debian10.sh:176-189` 只 `ls` 与 `dpkg -I`）。

```bash
# 1) 前端产物（dist 不入库，构建脚本会检查它是否存在）
( cd linux/ui && npm ci && npm run build )

# 2) 容器内测试（glibc 2.28 基线）
STAGE=test   ./linux/scripts/build-debian10.sh

# 3) 容器内打包
STAGE=bundle ./linux/scripts/build-debian10.sh

# 4) 从 Docker 命名卷导出 deb 到宿主机（脚本不做这一步）
mkdir -p linux/dist
docker run --rm \
  -v miaosou_build:/build \
  -v "$PWD/linux/dist:/out" \
  debian:buster \
  bash -lc 'cp /build/target/release/bundle/deb/*.deb /out/'

# 5) 校验确实是本次构建的产物，再生成校验和
ls -l linux/dist/*.deb
shasum -a 256 linux/dist/miaosou_0.4.0_amd64.deb | tee linux/dist/miaosou_0.4.0_amd64.deb.sha256
```

> 卷名默认是 `miaosou_build`（`build-debian10.sh:50` 的 `BUILD_VOLUME`）。若改过该变量，第 4 步要同步。
> 第 5 步的 `ls -l` 不要省略：`linux/dist/` 里可能残留上一次的包（该目录被 gitignore），只校验 sha256 而不看时间戳，容易把旧包当成新产物发出去。

离线分发，仓库中**没有** GitHub Release 自动化。

> 附注：`TESTING.md:53` 写「产物在 `linux/dist/`」，与脚本实际行为不符——这一步需要人工执行。

### 4.4 本次实测结果

| 检查 | 结果 |
|---|---|
| `cargo test --workspace` | ✅ 589 passed / 0 failed / 2 ignored |
| `cd search-cache && cargo test` | ✅ 1191 passed / 0 failed / 2 ignored |
| `cd linux/src-tauri && cargo test --features custom-protocol` | ✅ 34 passed / 0 failed / 3 ignored |
| `cd linux/ui && npm test` | ✅ 276 passed / 32 files |
| `cargo fmt --check`（两个 workspace） | ✅ 干净 |
| `cargo clippy -D warnings`（两个 workspace） | ✅ 干净 |
| `tsc --noEmit` / `eslint` / `prettier --check` | ✅ 干净 |
| deb 解包 | ✅ `Depends: libayatana-appindicator3-1, libwebkit2gtk-4.0-37, libgtk-3-0`，Installed-Size 12348 |

> 结论：本地门禁全绿，代码质量基线良好。问题集中在**运行期逻辑**与**流程覆盖**，不是编译/测试失败。

---

## 5. 发现的问题

严重度定义：**P1 = 核心功能静默失效或首屏体验受损**；**P2 = 功能缺口/数据陈旧**；**P3 = 一致性、文档、边角**。

### P1-1 watcher 无法重启，改配置后旧根污染索引　`已修复`

**位置**：`linux/src-tauri/src/index.rs:293-316`

```rust
pub fn restart_watcher(...) {
    if self.shutting_down.load(Ordering::SeqCst) { return; }   // 295
    self.shutdown_watcher();                                  // 298  ← 置 true
    match FsWatcher::start(...) { ... }
}

pub fn shutdown_watcher(&self) {
    self.shutting_down.store(true, Ordering::SeqCst);          // 311
    ...
}
```

精确的执行序列：

1. **首次** `restart_watcher`（启动路径）：`shutting_down == false` → 通过守卫 → 调用 `shutdown_watcher()` 把标志置 `true`（此时没有旧 watcher，只是空转）→ 随后 `FsWatcher::start` **成功**；
2. **之后任何** `restart_watcher`（改配置、重建完成、`has_watcher() == false` 的补偿路径）：守卫在 295 行直接 `return`，**连 `shutdown_watcher()` 都不会执行**。

由此产生两个叠加后果：

- **新配置没有实时监控**：用户改监控根/忽略路径后索引已重建，但新根的事件不会被监听；
- **旧 watcher 从未被停止**：它仍持有同一个 `Arc<IndexHandle>` 与**旧** `IndexConfig`，继续把旧根路径的 `FsEvent` 交给 `apply_fs_events`。而 `SearchCache::scan_path_recursive` 只检查路径是否存在与 ignore 规则，**没有校验路径是否在新 root 之下**（`cache.rs:698-734`），`create_node_chain` 还会从 `/` 逐级建链，因此旧根的新增文件可能被插入新索引。

触发场景：设置里改监控根 / 忽略路径 / 包含路径 → `set_watch_config` → `ensure_ready` → 重建 → `restart_watcher`（静默 return）。

**注意排查陷阱**：由于旧 watcher 仍在运行，索引并非「只在手动重建/重启时更新」——旧根下的变化仍会实时进入索引，甚至可能把旧根的文件插到新根索引里。现场看到的「实时更新还在，但搜不到新根内容」正是这个状态，比完全停更更隐蔽。

**修复方向**：把「进程退出」与「替换 watcher」拆成两个状态；`shutting_down` 只在 `flush()` / `RunEvent::Exit` 路径置位，`restart_watcher` 内部的停止不应设置该标志。修复后还需保证旧 watcher 在 join 之前不再投递事件（例如先停发、再 join），否则短暂窗口内仍可能有旧根事件进入。

#### P1-1b 构建中切换配置会被丢弃，旧构建结果仍会发布

这是一个**独立于 `shutting_down`** 的缺口，位于 `ensure_ready`：

```rust
// index.rs:368-372
if self.is_building() {
    eprintln!("[miaosou] 索引正在构建中，忽略本次配置更新");
    return;                       // ← 新配置被丢弃
}
```

而重建线程发布结果时（`index.rs:479-487`）只写回**自己那份 config**，没有任何代际校验：

```rust
match cache {
    Some(cache) => {
        if let Ok(mut guard) = handle.cache.lock() { *guard = Some(cache); }
        if let Ok(mut guard) = handle.loaded_config.lock() { *guard = Some(config.clone()); }
```

`config_generation` 只在**读缓存**分支校验（`index.rs:398`），**`rebuild` 分支完全没有使用**。因此存在竞态：

| 时刻 | 事件 |
|---|---|
| t0 | 用户在配置 A 下触发全量重建（1M 文件约 1.7s） |
| t1 | 用户改到配置 B → `ensure_ready(B)` 看到 `is_building() == true` → 直接 return |
| t2 | A 的构建完成 → 发布为当前索引，`loaded_config = A` |

结果：**界面/配置已是 B，索引与 watcher 仍是 A**，且没有任何后续补偿。用户需要再改一次配置或手动重建。

**修复方向**：
1. `is_building` 早退时记录「pending config」而非丢弃；
2. `rebuild` 发布前校验 `config_generation`，不匹配则丢弃结果并立即用最新配置重启；
3. 把「连续切根后只保留最后一次配置」列为验收条件（切 A→B→C，最终索引与 watcher 都必须是 C）。

### P1-2 冷启动首屏可能为空，且 `index_ready` 无人消费　`已修复`

**位置**：`linux/ui/src/hooks/useFileSearch.ts:404-408`、`linux/ui/src/hooks/useAppPreferences.ts:80-96`、`linux/src-tauri/src/index.rs:534-541`

代码可证明的部分：

- `App.tsx:45` 先调用 `useFileSearch()`，`App.tsx:204` 才调用 `useAppPreferences()`；
- `useFileSearch` 挂载即执行 `handleSearch({ query: '' })`；
- `start_logic` 由 `useAppPreferences` 的 effect 异步发出，与首次搜索几乎同时派发；
- `IndexHandle::search` 在缓存为 `None` 时返回**空结果**（而非错误或 loading）。

**能确定的结论**：如果首次搜索先于索引就绪到达后端，空结果会被当作最终结果保留（`SEARCH_SUCCESS` 会置 `initialFetchCompleted = true`）。**冷启动实际命中该先后的概率需要启动测量**——索引加载/扫描耗时远大于派发间隔，可能性很高，但本文不做「几乎总是」的断言。

更关键的是**没有恢复机制**：
- `emit_ready` 发送的 `index_ready` 事件（`index.rs:633-638`）在 `linux/ui/src` 中**没有任何监听者**（`grep index_ready` 无结果）；
- `app_lifecycle_state` 只用于状态栏图标与「重建索引」按钮禁用态，不会重发查询。

因此：冷启动后即使索引很快就绪，界面也会停在首次空结果上，**必须手动改一次输入**才出结果。点状态栏「重建索引」后同理，列表保持旧数据。

**修复注意（重要）**：不要在 `index_ready` 回调里直接用 `currentQuery` / `currentDirectoryQuery` 重查。

- `currentQuery` 来自 `SEARCH_SUCCESS` 的 payload（`useFileSearch.ts:147-153`），语义是**上次成功查询的输入**；
- 用户正在输入时，输入框值在 `useFilesTabState` 的本地 state 与 `latestSearchRef`（`useFileSearch.ts:214,229`）里，尚未提交；
- 用 `currentQuery` 重查会退回到旧关键字，把用户刚输入的内容覆盖掉。

正确做法：重查时读取 `latestSearchRef.current`（或由 `useFilesTabState` 提供当前输入值），保持「最新输入优先」。

**修复方向**：监听 `index_ready`（或 lifecycle 变 `Ready`）→ 用**最新输入**重跑一次；`Initializing` 期间显示 loading 而非 empty。

### P1-3 最大的 crate 不在 CI，TESTING.md 的命令直接报错　`已修复`

**位置**：`Cargo.toml:2`、`TESTING.md:9`、`.github/workflows/rust-ci.yml:32`

- 根 `Cargo.toml` 有 `exclude = ["search-cache"]`，所以 `cargo test --workspace` 不含 search-cache；
- `TESTING.md:9` 写 `cargo test -p search-cache`，在根目录实测报错：
  `error: package ID specification 'search-cache' did not match any packages`；
- `rust-ci.yml` 只跑根 workspace 的 test，search-cache 的 **1191 个测试在 CI 中从不执行**；
- 唯一涉及 search-cache 的 CI job 是 `bench`，只在 push main 或标题 `perf:` 的 PR 触发，且只跑 criterion。

**为什么是 P1**：search-cache 的**自身测试套件**（1191 个用例，覆盖查询语法矩阵、过滤器边界、高亮、持久化编解码、失效与并发）在 CI 中从不执行。0.3.5 改的正是 `namepool` + `search-cache` 大小写不敏感路径，这类改动目前没有对应的自动门禁。

**但需要收窄一个说法**：不能说「核心逻辑没有任何自动门禁」。`rust-ci.yml` 的 `linux-shell` job（`rust-ci.yml:102-106`）会跑：
- `cargo test --features custom-protocol`：壳层真实扫描 + 搜索、持久化往返、增删事件（`index.rs:655,689,751`）；
- `cargo test -- --ignored`：真实 inotify 事件流。

这些测试**间接**调用了 `SearchCache::walk_fs_*`、`try_read_persistent_cache`、`search_query_with_options`，所以不是零覆盖。缺口在于：**search-cache 自带的边界用例（尤其 query/filter/highlight 矩阵）没有被执行**，而壳层测试只覆盖其中很小的一类路径。

**修复方向**：CI 增加 `working-directory: search-cache` 的 fmt / clippy / test job；`TESTING.md` 改为 `cd search-cache && cargo test`。另需决定 `exclude` 是否为有意设计（若只是为了 isolation，可在文档中写明并用独立 job 覆盖）。

### P2-1「事件」页签是死功能，多组事件名前后端不匹配　`已修复`

| 事件 | 前端监听 | 后端发送 | 结论 |
|---|---|---|---|
| `fs_events_batch` | `tauriEventRuntime.ts:169` | 无 | 事件页签永远为空 |
| `icon_update` | `tauriEventRuntime.ts:176` | 无（图标改为随 `get_nodes_info` 内联返回） | 监听器空转 |
| `quicklook-keydown` | `tauriEventRuntime.ts:182` | 无 | 监听器空转 |
| `index_ready` | 无 | `index.rs:633` | 发送后无人消费（见 P1-2） |

`processedEvents` 在后端硬编码为 0（`index.rs:627`），状态栏「事件」计数恒为 0。

### P2-2 索引只在正常退出落盘，空闲刷盘从未接线　`已修复`

- `flush()` 仅在 `main.rs:179`（`ExitRequested`）与 `main.rs:189`（`Exit`）调用；
- `search_activity.rs` 的 `IDLE_FLUSH_INTERVAL` / `search_idles()` 均标 `#[allow(dead_code)]`，注释仍写「PoC 阶段还没有真实缓存」；
- 后果：崩溃、`kill -9`、掉电会丢失**本次会话**的索引更新。

**需要修正一个说法**：丢失的是「本次会话的增量」，不是整个索引。只要 `~/.config/miaosou/index.db` 是上一次正常退出时写下的，下次启动会**加载该旧快照**（`index.rs:381-419`），而不是全量重扫。代价是：快照之后发生的所有变化都缺失（见 P2-3）。

**实现提示**：空闲保存不需要新接口，`flush_snapshot_to_file()`（`cache.rs:815-838`）是**非消费式**的——它 `take_slab()` 后写入，再把 slab `put_slab()` 放回，索引可继续使用。可以直接由 `search_idles()` 驱动，定时调用它而不是 `flush_to_file(self)`。

### P2-3 关机期间的文件变化不会自动对账　`已修复`

- 加载持久化索引后直接 `restart_watcher`（`index.rs:397-419`），**没有**对比磁盘补差价的步骤；
- inotify 无历史回放能力；
- 上游 macOS 依赖 FSEvents event-id 回放，而 Linux shim 中 `current_event_id` / `last_event_id_before_time` / `event_id_to_timestamp` 一律返回 0（`cardinal-sdk/src/utils.rs:16-40`）；
- `search-cache` 提供了 `rescan_with_walk_data()` / `rescan()`（`cache.rs:765,777`），壳层**从未调用**。

**后果（已复现）**：有可用旧快照时，重启会直接加载它。应用关闭期间**删除**的文件仍留在索引中（搜索能搜到、打开失败），**新增**的文件缺失（搜不到），直到用户改配置、手动重建或再次触发重建。README「已知限制」未记录此条。

**成本需要按「后台全量对账」估算，不是增量**：

```rust
pub fn rescan_with_walk_data<F>(&mut self, walk_data: &WalkData<'_, F>) -> Option<()> {
    let Some(new_cache) = Self::walk_fs_with_walk_data(walk_data, self.stop) else { ... };
    *self = new_cache;          // 整体替换，不是按路径修补
    Some(())
}
```

语义是「重新遍历整棵树并替换 `*self`」，耗时接近一次全量建索引（1M 文件约 1.7s），且在 `&mut self` 期间持锁，搜索会被阻塞。因此：

- 不要在启动路径上同步调用，应放到后台线程 + 就绪后再发布（复用 `rebuild` 的线程模型更合适）；
- 更省的替代方案是记录「上次退出时间」，仅在快照明显陈旧或检测到 `index.db` 的 mtime 早于目录 mtime 时才对账；
- 无论采用哪种，都建议先把该限制写进 README。

### P2-4 增量扫描不应用目录名忽略规则，`node_modules` 会被收进索引　`已修复`

**这是本节最严重的一条**，独立于前后端默认表漂移。

全量扫描用 `WalkData::new_with_ignore_names(..., DEFAULT_IGNORE_DIR_NAMES, ...)`（`index.rs:448-455`），因此 `node_modules` / `target` / `.git` / `__pycache__` 等会被按目录名跳过。

但增量路径完全不同：

```rust
// search-cache/src/cache.rs:721-727（scan_path_recursive 内）
let walk_data = WalkData::new(          // ← 没有 ignore_dir_names 参数
    path,
    self.file_nodes.ignore_paths(),
    self.file_nodes.include_paths(),
    true,
    || self.stop.load(Ordering::Relaxed),
);
```

`WalkData::new` 内部委托 `new_with_ignore_names(..., &[], ...)`（`fswalk/src/lib.rs:194-209`），即**目录名忽略列表为空**。同时 `SearchCache::should_ignore`（`cache.rs:687-693`）也只查路径级 `ignore_paths` / `include_paths`，不查目录名。

**已复现**：一个已有 `node_modules` 的项目目录收到增量事件（例如 `npm install` 修改了 `node_modules` 下的文件）后，`scan_path_recursive` 会递归扫描该子树，把依赖文件收入索引；而同样的目录在**全量扫描时会被跳过**。

后果：
- 索引内容取决于「是先有目录还是先有事件」——非确定性；
- `npm install` / `cargo build` / `git checkout` 之后，构建产物可能大量涌入索引；
- 与 `DEFAULT_IGNORE_DIR_NAMES` 的设计意图（0.3.5 明确为「显著拖慢索引与实时监控」而加）直接矛盾。

**修复方向**：把目录名规则纳入 `SearchCache`（例如保存一份 `ignore_dir_names`，在 `should_ignore` 与 `scan_path_recursive` 的 `WalkData` 中同时生效）。注意 `fswalk::should_ignore_dir_name` 已实现「include 路径优先」语义，可直接复用。

#### P2-4b 前后端默认路径表漂移（独立的小问题）

`useIgnorePaths.ts:5` 注释声称与 `index.rs:77` 一一对应，实测差异：

- **仅后端有**：`/var/lib/snapd`、`/var/lib/flatpak`、`/var/lib/systemd/coredump`、`~/.local/state`
- **仅前端有**：无（前端是后端旧版的子集）

需要修正一个判断：`~/.yarn`、`~/.rustup`、`~/.thumbnails` 虽然不在前端路径表里，但它们在 `DEFAULT_IGNORE_DIR_NAMES`（`index.rs:153,155,176`）中，**全量扫描仍会跳过**。所以真正只靠路径表、又在前端缺失的只有上面 4 条。

运行影响：`useStoredState` 首次启动会把前端默认表写入 localStorage，并作为**显式 `ignorePaths`** 下发给 `start_logic`；后端 `build_index_config` 只在 `ignores.is_empty()` 时才使用 `default_ignore_paths()`（`commands.rs:349-351`）。因此这 4 条路径规则在正常启动路径下不生效。

**建议**：单一事实源——由后端通过命令返回默认忽略表，前端仅负责展示与持久化用户修改。注意这只解决路径表，不解决 P2-4 的目录名规则缺口。

### P3-1 `tag:` 在 Linux 上必然失效且会报错　`已修复`

`search-cache/src/query.rs:499-504` 接受 `tag:` 并进入 `evaluate_tag_filter`：

- `base` ≤ 10000：逐个读 `com.apple.metadata:_kMDItemUserTags` xattr（`file-tags/src/lib.rs:54-60`），Linux 上恒为空；
- `base` > 10000：调 `mdfind`（`file-tags/src/lib.rs:36`），Linux 上命令不存在 → `io::Error` → 整次搜索返回错误。

README 写「暂不支持」，但实际是「静默空结果 / 报错」而非显式拒绝。建议在 `cardinal-syntax` 或命令层显式返回 `tag: 在 Linux 上不受支持`。

### P3-2 应用自身的数据目录进入索引　`已修复`

默认忽略表包含 `~/.cache`、`~/.local/state` 等，但**不含 `~/.config/miaosou`**。前端默认监控根是 `$HOME`，因此：

- `~/.config/miaosou/index.db`（1.3–6.3MB）会作为普通文件进入索引 —— 静态噪声，影响很小；
- `~/.config/miaosou/.window-state.json` 是真正的运行时噪声源：窗口焦点/移动/缩放会触发去抖保存（`window_state.rs` 的 `SAVE_DEBOUNCE = 800ms`），每次落盘都产生 inotify 事件 → `scan_path_recursive` 重扫该文件。

单文件重扫成本很低，但属于可避免的自引用事件；建议把 `~/.config/miaosou` 加入默认忽略表（后端与前端同时）。

### P3-3 空查询返回全量索引　`未改动`

`cache.rs:340-342` 的 `search_empty()` 返回 `name_index` 全部索引。前端清空搜索框时 `searchParamOrNull` 把空串转成 `null`（`useFileSearch.ts:191`），两个字段都为 `None` → 走这条路径，1M 文件至少约 4MB（`SlabIndex` 为 u32）的索引数组，再经 Tauri v1 的 JSON IPC 序列化后体积更大。虽只发生在空查询，但清空输入框即可触发，建议评估是否需要分页或截断。

### P3-4 文档与代码不一致　`已修复`

| 位置 | 问题 |
|---|---|
| `linux/ui/src/tray.ts:3-10` | 仍称「v1 没有运行时移除托盘 API，Linux 下为无操作（托盘常驻）」，与 0.4.0 已实现的 `TrayState::set_enabled`（destroy/rebuild）矛盾 |
| `linux/ui/src/tray.ts:9`、`linux/src-tauri/src/identity.rs:6` | 引用 `PORTING.md`，该文件已在 0.3.4 删除 |
| `linux/README.md:36` | 仍写「UOS V20 实机出图 / 中文输入 / 完整链路 ⬜ 待验证」，而 CHANGELOG 0.4.0 已是基于实机反馈的修复 |
| `linux/src-tauri/src/search_activity.rs:1-4` | 注释仍为「PoC 阶段还没有真实缓存」 |
| `TESTING.md:9` | `cargo test -p search-cache` 在根目录报错（见 P1-3） |
| `linux/scripts/build-debian10.sh:87-89` | builder 镜像未安装 `libayatana-appindicator3-dev`（`Dockerfile.debian10:30` 有装）。因 `libappindicator-sys` 通过 `libloading` 运行时加载，不影响编译，deb 依赖也正确，属一致性瑕疵 |

### P3-5 其他观察　`未改动`

- **空态文案**：冷启动空查询时显示「`""` 没有匹配结果 / 尝试调整关键字」，对「索引尚未就绪」是误导性提示（与 P1-2 同源）。
- **托盘默认关闭**：`trayIconPreference.ts` 在无存储时返回 `false`，而 `main.rs` setup 总是先创建托盘、再由前端首次 effect 销毁 → 每次启动有短暂图标闪现（设计文档 4.3.4 已接受此取舍）。
- **`namepool` 只增不减**：`NAME_POOL` 是进程级 `LazyLock`，`NamePool` 没有 clear/remove（`namepool/src/lib.rs` 只有 `new/push/casefold/search_*`）；`remove_node` 只清 `name_index` 里的名字（`name_index.rs:125-133`），不回收池条目。多次重建/大量删除后池会累积历史文件名。正确性不受影响（查询是「池里找名字 → 用 `name_index.get(name)` 映射回节点」），但每次字面量查询都要线性遍历整个池（`search_substr` 等均为 `for (name, _lower) in self.inner.lock().iter()`），**长会话下查询会随池增大而变慢**。
- **`flush_to_file` 是消费式**：签名 `pub fn flush_to_file(self, ...)`（`cache.rs:840`）按值接收；壳层先 `take()` 再落盘，若写入失败，内存索引已被移走，无法重试，只能下次启动重建。
- **`file-tags` 在 Linux 上仍被编译**：`search-cache` 依赖它，`plist` + `xattr` 依赖链增加了 Linux 二进制的无用体积（功能见 P3-1）。

---

## 6. 已核对但**不构成**问题的点

分析过程中曾怀疑以下问题，经代码验证后排除，记录以免后续误改：

| 疑点 | 结论 |
|---|---|
| 删除目录时 `ItemModified` 不给 `ItemRemoved`，是否留下残留子树？ | `event_flag_for`（`watcher.rs:435-442`）对已不存在路径返回 `ItemModified` 且无 `ItemIsDir/File` → `scan_type` 为 `SingleNode` 或 `Folder`；`scan_path_recursive` 首行检测 `NotFound` 即 `remove_node_path`，`remove_node` 递归删除整棵子树（`cache.rs:796-813`）。**正确** |
| 持久化索引版本不匹配会不会加载出错误数据？ | `PersistentStorage.version` 是 `Num<LSF_VERSION>`（`typed-num` 编译期定长），postcard 解码时版本不同会直接解码失败 → 走 `Err` → 全量重建。**安全** |
| 索引格式化/静态检查是否漂移？ | 两个 workspace 的 `cargo fmt --check` 与 `clippy -D warnings` 均干净。**无问题** |
| deb 依赖是否缺少 appindicator？ | 解包确认 `Depends: libayatana-appindicator3-1`。**正确** |
| 剪贴板实现是否用错 GTK API？ | `gtk 0.15.5` 的 `Clipboard::set_with_data(&[TargetEntry], Fn(&Clipboard,&SelectionData,u32))` 与 `clipboard.rs` 调用一致；单测覆盖 URI 编码与三种 MIME。**正确** |
| 单实例是否会残留 socket 阻塞下次启动？ | Primary 拿 flock 后先 `remove_file(socket)` 再 `bind`；`InstanceGuard::drop` 删除 socket；`flock` 随进程退出释放。**正确** |
| `.yarn` / `.rustup` / `.thumbnails` 未进前端默认表，是否一定没被忽略？ | **不一定**。这三项在 `DEFAULT_IGNORE_DIR_NAMES`（`index.rs:153,155,176`）里，全量扫描按目录名仍会跳过。真正只靠路径表、前端又缺失的只有 `/var/lib/snapd`、`/var/lib/flatpak`、`/var/lib/systemd/coredump`、`~/.local/state`。 |
| 前端默认表缺 `.yarn` 等三项，是否说明前后端表已失效？ | 否。目录名规则与路径表是两套机制，前端缺项只影响路径表部分（见 P2-4 修订版）。 |

---

## 7. 建议的修复顺序

| 顺序 | 事项 | 类型 | 预估 |
|---|---|---|---|
| 1 | 修 `shutting_down` 语义（P1-1）✅ | 逻辑 bug，小改动 | 0.5 天 + 回归测试 |
| 2 | 修构建中切配置被丢弃 + `rebuild` 缺代际校验（P1-1b） | 逻辑 bug，需并发测试 | 1 天 |
| 3 | 监听 `index_ready` 用**最新输入**重查（P1-2） | 首屏体验 | 0.5 天 + 前端测试 |
| 4 | search-cache 进 CI + 修 TESTING.md（P1-3） | 流程 | 0.5 天 |
| 5 | 增量扫描应用目录名忽略（P2-4） | **数据正确性** | 1 天 + 用例 |
| 6 | 默认忽略表单事实源（P2-4b） | 一致性 | 0.5 天 |
| 7 | 启动后台对账（P2-3）+ 空闲快照（P2-2） | 数据陈旧/健壮性 | 1.5 天 |
| 8 | 事件页签：接线或明确移除（P2-1） | 功能缺口 | 1~2 天 |
| 9 | 发布流程脚本化（导出 deb）+ 文档同步 + `tag:` 显式拒绝 + 自索引排除（P3-1/2/4） | 收尾 | 1 天 |

**建议先做 1–4**：四项都是小改动，分别对应「实时索引静默失效」「切根竞态」「首屏空结果」「核心 crate 无门禁」。

**P2-4（增量扫描忽略规则）建议与 1–4 并行推进或紧随其后**：它会让 `node_modules` 按事件时序非确定性地进入索引，是本文档中唯一「结果取决于操作顺序」的数据正确性问题。

**验收条件（补充）**：
- 连续切根 A→B→C 后，索引内容与 watcher 监控根都必须是 C；
- 在含 `node_modules` 的目录中触发一次增量事件，索引数量不应增加依赖文件；
- 冷启动首次搜索若落在索引就绪前，就绪后应自动重查且**不覆盖用户正在输入的内容**。

> 预估为单人工作量参考，假设已有代码上下文；未包含 UOS 实机复验时间。

---

## 8. 附录：关键文件索引

| 主题 | 文件 |
|---|---|
| 产品定位与性能数据 | `README.md`、`linux/README.md` |
| 版本演进与已修问题 | `CHANGELOG.md` |
| 测试分层 | `TESTING.md` |
| 0.4.0 设计依据 | `docs/design/2026-11-17-uos-startup-clipboard-tray-single-instance.md` |
| 品牌/环境变量单一入口 | `linux/src-tauri/src/identity.rs` |
| IPC 契约 | `linux/src-tauri/src/commands.rs` |
| 索引管线 | `linux/src-tauri/src/index.rs` |
| 实时监控 | `linux/src-tauri/src/watcher.rs` |
| 查询执行 | `search-cache/src/query.rs`、`search-cache/src/cache.rs` |
| 持久化格式 | `search-cache/src/persistent.rs` |
| 目标机构建 | `linux/scripts/build-debian10.sh`、`Dockerfile.debian10` |

---

## 9. 修复与验收（2026-12-02）

第 9.4 节记录 12 月 2 日在 macOS 上的验证结果，Linux 构建和测试复验见第 9.6 节。

### 9.1 问题 → 改动对照

| 问题 | 状态 | 改动要点 |
|---|---|---|
| **P1-1** watcher 无法重启 | ✅ 已修 | `restart_watcher` 拆成 `replace_watcher`（不置标志）+ `shutdown_watcher`（仅退出路径置 `shutting_down`）；新增 `stop_watcher_thread` |
| **P1-1b** 构建中切配置被丢弃 | ✅ 已修 | `ensure_ready`/`rebuild` 的早退改为写入 `pending_config`；`rebuild` 发布前校验 `config_generation`，过期则丢弃并 `rebuild_pending` |
| **P1-2** 首屏空结果 / `index_ready` 无人消费 | ✅ 已修 | 前端新增 `subscribeIndexReady`；就绪时用 `latestSearchRef`（最新输入）重查；`Initializing`/`Updating` 期间 0 结果显示 loading 而非空态 |
| **P1-3** search-cache 不在 CI | ✅ 已修 | `rust-ci.yml` 新增 `search-cache` job（fmt / clippy / test）；`TESTING.md` 改为 `cd search-cache && cargo test` |
| **P2-1** 事件页签死功能 | ✅ 已修 | `watcher.rs` 批次应用后 `emit_all("fs_events_batch")`；新增 `bump_processed_events` 累计计数 |
| **P2-2** 索引只在正常退出落盘 | ✅ 已修 | 新增 `IndexHandle::snapshot()`（非消费式，复用 `flush_snapshot_to_file`）+ `main.rs` 空闲快照线程（60s 轮询，`search_idles()` 为真才写） |
| **P2-3** 关机期间变化不对账 | ✅ 已修 | 加载快照后 `spawn_startup_reconcile` 后台全量对账；不阻塞启动、期间旧索引可查 |
| **P2-4** 增量扫描忽略目录名规则 | ✅ 已修 | `SearchCache` 新增 `ignore_dir_names` 字段；`should_ignore` 逐级检查祖先目录名；`scan_path_recursive` 改用 `new_with_ignore_names`；持久化格式 `LSF_VERSION` 6→7 |
| **P2-4b** 前后端忽略表漂移 | ✅ 已修 | 新增 `get_default_ignore_paths` 命令作为单一事实源；前端改为启动时拉取，内置表降级为兜底常量；后端表补 `~/.config/miaosou` |
| **P3-1** `tag:` 静默失效/报错 | ✅ 已修 | 非 macOS 分支显式 `bail!`；macOS 代码路径与导入加 `cfg` 门控 |
| **P3-2** 自身配置目录进索引 | ✅ 已修 | 默认忽略表加入 `~/.config/miaosou` |
| **P3-4** 文档与代码不一致 | ✅ 已修 | `tray.ts`、`identity.rs`（移除 `PORTING.md` 引用）、`linux/README.md`（UOS 实机状态）、`search_activity.rs`（删除 PoC 注释）、`TESTING.md` |
| **§4.3** deb 未导出到宿主机 | ✅ 已修 | `build-debian10.sh` 的 `bundle` 阶段复制到 `/src/linux/dist/` 并生成 `.sha256`；`TESTING.md` 同步 |

### 9.2 关键实现细节

**P1-1 语义拆分**

```rust
// 配置变更 / 重建后：只换 watcher，不动退出标志
pub fn replace_watcher(&self, app, config) {
    if self.shutting_down.load(..) { return; }   // 仅退出后拒绝
    self.stop_watcher_thread();                  // 不置 shutting_down
    ... FsWatcher::start(...)
}

// 仅退出路径
pub fn shutdown_watcher(&self) {
    self.shutting_down.store(true, ..);
    self.stop_watcher_thread();
}
```

**P1-1b 代际校验**

```rust
let generation = self.config_generation.fetch_add(1, SeqCst) + 1;   // 构建开始
...
let stale = handle.config_generation.load(SeqCst) != generation;    // 发布前
if stale { handle.building.store(false, ..); handle.rebuild_pending(&app); return; }
```

**P2-4 目录名规则贯穿全量与增量**

`SearchCache` 现在保存 `ignore_dir_names`，并且：

- `should_ignore` 对事件路径**逐级祖先**检查，解决「事件是文件、规则匹配目录名」的问题；
- `scan_path_recursive` 的 `WalkData` 改为 `new_with_ignore_names`；
- `rescan` / `rescan_with_walk_data` 沿用缓存已有规则（新增 `WalkData::with_ignore_dir_names`，要求 `F: Copy`）；
- 持久化新增 `ignore_dir_names` 字段，加载时恢复。

### 9.3 新增测试

| 测试 | 位置 | 验证内容 |
|---|---|---|
| `replacing_watcher_is_not_blocked_by_prior_replace` | `linux/src-tauri/src/index.rs` | 连续两次 `replace_watcher` 都成功；`shutdown_watcher` 之后才拒绝 |
| `config_change_during_build_is_remembered` | 同上 | 构建期配置进入 `pending_config` |
| `stale_build_generation_is_detected` | 同上 | 构建期推进代际后旧代际被判过期 |
| `incremental_event_in_node_modules_is_ignored` | 同上 | 壳层端到端：`node_modules` 内事件不改变节点数 |
| `reconcile_buffers_incremental_events` | 同上 | 启动对账期间的增量进入重放缓冲 |
| `incremental_scan_honors_ignore_dir_names` | `search-cache/src/cache/tests/part_b.rs` | 内核层：增量重扫遵守目录名规则 |
| `tag_unsupported_message_is_actionable` | `search-cache/src/query.rs` | 拒绝信息同时含 `tag:` 与 `macOS` |
| `re-runs the latest query when index_ready fires` | `linux/ui/src/hooks/__tests__/useFileSearch.test.ts` | 就绪后用**最新输入**重查（而非 `currentQuery`） |
| `does not re-query on index_ready when the input is empty` | 同上 | 空输入不触发全量查询 |
| `uses the backend default table when the command resolves` | `linux/ui/src/hooks/__tests__/useIgnorePaths.test.ts` | 后端表优先于兜底常量 |

### 9.4 验收结果（本地，macOS 开发机）

| 门禁 | 结果 |
|---|---|
| 根 workspace `cargo test --workspace` | ✅ **589 passed / 0 failed / 2 ignored** |
| `cd search-cache && cargo test` | ✅ **1193 passed / 0 failed / 2 ignored**（修复前 1191，+2） |
| `cd linux/src-tauri && cargo test --features custom-protocol` | ✅ **39 passed / 0 failed / 3 ignored**（修复前 34，+5；连跑 15 次无偶发失败） |
| `cargo fmt --check`（三个 workspace） | ✅ 全部干净 |
| `cargo clippy -D warnings`（三个 workspace） | ✅ 全部干净 |
| 前端 `npm test` | ✅ **279 passed / 32 files**（修复前 276，+3） |
| `tsc --noEmit` / `eslint` / `prettier --check` | ✅ 干净 |
| `vite build` | ✅ 成功（366.94 kB js / 35.08 kB css） |
| CI YAML 解析 | ✅ `rust-ci.yml` 含 `rust` / `search-cache` / `linux-shell` / `bench` 四个 job |
| `bash -n build-debian10.sh` | ✅ 语法通过 |

### 9.4b 修复过程中新发现的缺陷

修复与验收时反复运行测试，暴露出一个分析阶段未发现的问题：

**并发搜索会互相取消（`search-cancel` 的全局原子）**

- `IndexHandle::search` 原本为每次查询调用 `CancellationToken::new_search()`，
  它会对进程级 `ACTIVE_SEARCH_VERSION` 执行 `fetch_add`；
- `is_cancelled()` 只比较 token 版本与当前全局版本，因此**任何一次新搜索都会把
  正在进行的那次标记为已取消**；
- 表现：并行执行时 `search_substr` 在 `CANCEL_CHECK_INTERVAL`（65536）边界返回
  `None`，查询结果随机变空。桌面端单用户通常一次只有一个查询，掩盖了该问题；
- 修复：`IndexHandle::search` 改用 `CancellationToken::noop()`，取消语义交给
  前端版本号（`searchVersionRef`）+ 后端索引锁保证；
- 顺带修掉一个测试基础设施缺陷：`temp_root` 用 `Instant::now().elapsed()`
  （几乎恒为 0）生成目录名，并发测试会复用同一临时目录。改为进程内计数器的
  单调唯一值。

验证：修复后连续运行 15 次 `cargo test --features custom-protocol`，全部
39 passed / 0 failed。

### 9.5 未覆盖项

- **UOS V20 实机**：本次未在目标机验证。建议按 `TESTING.md` 第 5 节回归，重点：
  - 连续切监控根 A→B→C 后，搜索结果只来自 C；
  - 冷启动首屏在索引就绪后自动出结果；
  - 事件页签能收到增量事件、计数增长；
  - `tag:` 查询返回明确的「仅 macOS 支持」错误。
- **P3-3 空查询返回全量索引**：未改动，仍作为待评估项（清空输入框会拉全量 `SlabIndex`）。
- **P3-5 其他观察**：托盘默认关闭的启动闪现、`NAME_POOL` 只增不减，均未改动（属设计取舍或需单独评估）。

### 9.6 Debian 10 复验（2026-12-03）

在 Debian 10.13 amd64 容器中，根工作区通过 569 项测试，独立的 `search-cache` 通过 1,107 项测试。Linux Clippy 的未使用导入已修复。大小写搜索用例用不同的父目录保留两种文件名拼写。文件读取权限用例分别以普通用户和 root 运行，按各自的实际读取权限断言结果。

Node.js 20 的前端生产构建和 279 项测试通过。`STAGE=test` 通过 40 项壳层常规测试和 3 项额外测试，含真实 inotify 事件。`STAGE=bundle` 生成 `amd64` 安装包、二进制和同名 `.sha256` 文件，导出至 `linux/dist/`。每次发布使用当次打包生成的校验值。

### 9.7 银河麒麟桌面 V10 SP1 软件源核对（2026-12-03）

银河麒麟桌面 V10 SP1 使用 APT，麒麟官方为该版本提供 `KYLIN-ALL 10.1` 仓库。将妙搜 0.4.0 安装包的 `Depends` 与该仓库的 `amd64` 索引逐项比对，三项直接依赖均有同名包。[麒麟官方软件源说明](https://archive.kylinos.cn/kylin/KYLIN-ALL/)

| 安装包声明的直接依赖 | 麒麟索引中的版本 | 官方包索引 |
| --- | --- | --- |
| `libgtk-3-0` | `3.24.23-1kylin2k10` | [main](https://archive.kylinos.cn/kylin/KYLIN-ALL/dists/10.1/main/binary-amd64/Packages.gz) |
| `libwebkit2gtk-4.0-37` | `2.28.1-1kylin1k7` | [universe](https://archive.kylinos.cn/kylin/KYLIN-ALL/dists/10.1/universe/binary-amd64/Packages.gz) |
| `libayatana-appindicator3-1` | `0.5.4-2` | [universe](https://archive.kylinos.cn/kylin/KYLIN-ALL/dists/10.1/universe/binary-amd64/Packages.gz) |

本次比对覆盖妙搜的三个直接依赖。两个包带有麒麟修订号，据此无法推断麒麟与 Debian 或 UOS 的整个软件源等同。银行定制镜像是否启用了相应组件、能否解析传递依赖，以及安装后能否启动并完成搜索，仍需在目标环境验证。当前安装包适用于 x86-64 架构。
