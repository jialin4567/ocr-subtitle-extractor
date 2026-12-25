# 桌面端内嵌 Streamable HTTP MCP Server 与可观测性底座设计

- **日期**：2026-12-24
- **状态**：已定稿（经方案参谋架构盲审与用户拍板确认）
- **适用模块**：`apps/desktop/src-tauri`、`apps/desktop/src`（`ocr-core` 仅按需补极少量只读辅助/诊断日志，不下沉 MCP 协议层）

---

## 1. 目标与边界

让运行在另一台电脑（如 Linux 开发机上的 T3 Code / AI Agent）或本机客户端，通过标准 **MCP（Model Context Protocol, `2025-06-18`）Streamable HTTP** 协议直接对接正在运行的桌面端软件，一次性覆盖：

1. **可观测性与排障诊断**：实时/历史持久化日志（含 `ocr-core` 的 `tracing` 告警与 panic 记录）、任务列表与状态、`manifest.json` / `task_run_settings.json` / `results.jsonl` / `pre_ocr_decisions.jsonl` / `dedup_decisions.jsonl` / `vad_segments.json`、问题帧 JPEG 预览图、视频探针、字幕读取与本地拼写检查。
2. **业务控制与写入**：自动框选（Auto-ROI）、单帧试识别、创建与入队批量任务、暂停/恢复/取消任务、提取内封文本字幕、保存校对字幕（带乐观锁防误覆盖）。

**非目标（V1 不做）**：
- 不实现 SSE 长流推送、独立 `ocr mcp` stdio 进程、内置自签 HTTPS 证书生命周期、或物理删除任务目录（`remove_task`）的远程暴露。
- 暂缓 MCP Resources（现有 Tools 已完整覆盖所有查询需求，避免引入第二条数据读取授权通道）。

---

## 2. 架构总览

```text
  MCP Client (T3 Code / Claude / Cursor)
         │  POST /mcp (JSON-RPC 2.0, Authorization: Bearer <token>)
         ▼
  ┌──────────────────────────────────────────────────────────────┐
  │ apps/desktop/src-tauri                                       │
  │                                                              │
  │  McpServerManager (串行状态机: desired vs effective config)    │
  │    └─ axum HTTP Server (精准绑定 127.0.0.1 或选定网卡 IP)      │
  │         ├─ Auth & Header Guard (Bearer 常量时间比对, Origin,   │
  │         │    Host, MCP-Protocol-Version, 请求体大小/超时上限)  │
  │         ├─ Protocol Layer (MCP 2025-06-18, POST JSON / 202 / │
  │         │    GET 405 / DELETE 405)                           │
  │         └─ Tool Dispatcher (ReadOnly / ReadWrite 权限门禁)    │
  │              ├─ Read Tools ──► AppState + LogStore +         │
  │              │                 McpPathPolicy + ocr-core      │
  │              └─ Control Tools ─► TaskService + EventSink     │
  │                                  + Idempotency + Semaphore   │
  │                                                              │
  │  Logging Pipeline (logging.rs)                               │
  │    tracing Layer / runner::log                               │
  │      → 事件级完整脱敏 (ArcSwap<SecretSnapshot>, 零业务锁)      │
  │      → 内存环形缓冲 (AppState.logs, event_id)                 │
  │      → 有界后台写盘队列 (<data_dir>/logs/app.log, 轮转+drain) │
  └──────────────────────────────────────────────────────────────┘
```

---

## 3. 核心设计细则

### 3.1 切片 1：持久化日志与动态脱敏底座（`logging.rs`）

- **单向无锁脱敏**：
  - 定义不可变 `SecretSnapshot { secrets: Vec<String> }`，存放于 `ArcSwap<SecretSnapshot>`（或 `std::sync::RwLock` 极短临界区仅做 `Arc::clone`，严禁在日志回调内反向获取 `AppState.settings` 锁）。
  - 每次加载/保存设置或轮换 MCP Token 时，集中收集以下非空敏感串（长度 ≥ 4）刷新快照：`settings.api.api_key`、所有 `ocr_profiles[].api_key`、`proof_review.api_key`、`mcp.auth_token`；旧密钥在新密钥生效后保留至最近窗口（例如保留上一份快照做合并脱敏），防止在途请求尾日志泄露。
  - **事件级先构造再脱敏**：在 `tracing` Layer / `runner::log` 构造完整格式化消息（含字段）后一次性脱敏，再同时投递给内存缓冲与后台写盘队列，绝不在字节流 `io::Write` 切片边界做局部替换。
  - **字段源头禁录**：禁止把 `Authorization` header、完整 `Settings`、VLM 请求体或图片 base64 写入日志。
- **统一结构与去重**：
  - 每条日志分配全局单调递增 `event_id: u64`，格式为 JSONL（便于 `query_logs` 精确过滤与按 `event_id` 去重），字段：`id`, `ts_ms`, `level`, `target`, `task_id`, `message`。
  - `runner::log` 写入后直接进入内存缓冲 + 后台文件队列（不重复触发 `tracing::info!`）；`ocr-core` / `ocr-desktop` 的 `tracing` 事件（默认 `ocr_core=info,ocr_desktop=info,warn`）经 Layer 脱敏后进入后台文件队列，且 `WARN`/`ERROR` 同步进入内存缓冲（或打上 `source: "tracing"` 标记）以便前端与 MCP 可见。
- **有界后台轮转写盘与退出收尾**：
  - 日志目录：`<data_dir>/logs/`（便携模式 `<exe_dir>/data/logs/`，否则 `app_local_data_dir()/logs/`），当前文件 `app.jsonl`，单文件上限 `5 MiB`，保留最近 `5` 份归档（`app.1.jsonl`..`app.5.jsonl`），Unix 权限 `0o600`。
  - 后台专用写线程使用有界 channel（容量如 `4096`），队列满时原子递增 `dropped_count` 不阻塞调用线程；写盘出错记原子错误计数，严禁通过 `tracing` 递归上报自身错误。
  - **Panic Hook**：保留原 hook，同时使用独立最小写盘路径（直接追加到 `<log_dir>/panic.log`，不等待后台队列或业务锁）尽力记录 panic 位置与消息。
  - **退出收尾**：`RunEvent::Exit` 中执行有界 `flush_and_shutdown(Duration::from_secs(2))`。
- **诊断埋点补齐**：
  - `preview_ocr_frame` 与 `auto_detect_roi` 完成后写一条精简结构化 `tracing::info!`（视频文件名、时间戳、区域数/坐标、模型、耗时、识别摘要或脱敏错误，不含图片数据）。

### 3.2 切片 2：`TaskService` + `EventSink` + `Cancelled` 状态 + `McpPathPolicy`

#### A. 极轻 `EventSink` 与 `TaskService`
- 定义 `pub trait EventSink: Send + Sync + 'static`：
  - `emit_state(&self, tasks: &[TaskDto])`
  - `emit_progress(&self, payload: &ProgressPayload)`
  - `emit_log(&self, entry: &LogEntry)`
  - `emit_mcp_status(&self, status: &McpStatusDto)`
- 生产实现 `TauriEventSink(AppHandle)`；单测实现 `MemoryEventSink` / `NoopEventSink`。
- `runner::pump` / `run_task` / `log` / `emit_state` 接收 `Arc<dyn EventSink>`，不再直接依赖 `AppHandle`。
- 抽 `TaskService { state: Arc<AppState>, events: Arc<dyn EventSink> }`，统一承载 `start_task`、`pause_task`、`resume_task`、`cancel_task`、`remove_task`，Tauri IPC 与 MCP 共同调用，确保状态检查与迁移原子化。

#### B. 独立 `Cancelled` 终态与并发收尾契约
- `TaskStatus`（[dto.rs](file:///home/wxkk/paseo/ocr/apps/desktop/src-tauri/src/dto.rs#L1035)）新增 `Cancelled` 变体（序列化为 `"cancelled"`），前端任务状态徽章与筛选同步适配。
- 区分控制意图（`CancelIntent: None | Pause | Cancel | Remove`）：
  - `pause`：设置取消信号与 `Pause` 意图；后台执行者退出后落为 `Paused`（保留断点，可 `resume`），且关闭全局 `auto_advance`。
  - `cancel`：设置取消信号与 `Cancel` 意图；若任务在 `Waiting` / `Paused` 态则立即置为 `Cancelled`；若在 `Running` 态则标记 `cancelling: true` 并在执行者收尾时落为 `Cancelled`（保留任务记录与磁盘产物供诊断追溯，不写 `.completed`）。
  - 后台执行者完全释放 `active` 槽位前，禁止同一任务被重新认领或恢复；迟到的完成/失败事件不得覆盖已发出的 `Pause` / `Cancel` 意图。

#### C. 路径访问安全策略（`McpPathPolicy`）
按用户确认的三层防护模型集中校验，所有 MCP 工具共享：
1. **任务内部产物（严格沙箱）**：
   - 只接受 `task_id` + 固定产物类型枚举（`Manifest` / `RunSettings` / `Results` / `PreOcrDecisions` / `DedupDecisions` / `VadSegments` / `OutputSrt` / `Frame { region_index, frame_id }`），由服务端在 `tasks_root` 下解析路径并验证规范化路径严格位于 `tasks_root` 内。
2. **外部媒体与字幕读取**：
   - 拒绝空路径、相对路径穿越、设备路径 / Windows `\\?\` 与 UNC 路径（`\\server\share`）、符号链接指向敏感目录；
   - **黑名单强拦截**：禁止访问 `app_config_dir`（含 `settings.json`）、`log_dir`（只能走脱敏 `query_logs`）、用户敏感目录（`.ssh`、`.aws`、`.gnupg`、`.kube`、系统目录 `/etc`、`/proc`、`/sys`、`C:\Windows` 等）；
   - **扩展名白名单**：
     - 视频/媒体工具（`probe_video` / `extract_frame_preview` / `auto_detect_roi` / `preview_ocr_frame` / `start_task` / `export_text_subtitle`）：仅允许 `.mp4`, `.mkv`, `.mov`, `.avi`, `.webm`, `.m4v`, `.ts`, `.m2ts`, `.flv`, `.wmv`；
     - 字幕读取工具（`load_subtitle_file` / `spellcheck_subtitles`）：仅允许 `.srt`, `.ass`, `.ssa`, `.vtt`。
3. **字幕写入与导出**：
   - 仅允许 `.srt`, `.ass`, `.vtt`；同样强制通过黑名单与符号链接逃逸检查（校验已存在父目录 `canonicalize`）；
   - `save_subtitle_file` 若目标文件已存在，**强制要求传入 `expected_revision`**（由 `load_subtitle_file` 返回的 `sha256` 摘要），不匹配则拒绝写入返回冲突错误；写入采用同目录临时文件 + `fsync` + 原子替换；
   - `export_text_subtitle` 默认禁止覆盖已有文件（除非显式 `overwrite: true` 且通过安全路径校验）。

### 3.3 切片 3：HTTP 传输层、鉴权与只读诊断工具（`mcp/`）

- **依赖引入**：在 `apps/desktop/src-tauri/Cargo.toml` 显式引入 `axum`（最小 features：`http1, json, tokio`）、`sha2`（用于字幕 `expected_revision` 与常量时间校验辅助）、`subtle`（或手写无分支常量时间字节比较）、`if-addrs`（枚举本机网卡/Tailscale IP，供设置页下拉选择）。
- **Streamable HTTP 契约（`MCP 2025-06-18`）**：
  - `POST /mcp`：校验 `Content-Type: application/json`，请求体上限 `2 MiB`；接受单条 JSON-RPC 2.0 请求并返回 `200 application/json`；通知消息（如 `notifications/initialized`、`notifications/cancelled`）返回 `202 Accepted` 空体；
  - `GET /mcp`、`DELETE /mcp`：返回 `405 Method Not Allowed`（带 `Allow: POST`）；
  - `GET /health`：返回极简 `{"ok":true}`（不泄露版本、路径、密钥或任务数）；
  - `Accept` 兼容标准客户端携带 `application/json, text/event-stream`；
  - `MCP-Protocol-Version`：支持 `2025-06-18`（及 `2025-03-26` 协商），出现不支持的版本号返回 `400 Bad Request`；
  - 支持的方法：`initialize`、`notifications/initialized`、`ping`、`tools/list`、`tools/call`。
- **安全与鉴权中间件**：
  - 每次 `/mcp` 请求均实时读取最新原子 `McpAuthSnapshot`（无需重启监听即可热更新 Token 与权限模式）；
  - 强制 `Authorization: Bearer <token>`（常量时间比对，拒绝 query string 传 token）；
  - `Origin` 若存在则必须为允许来源（默认拒绝任意网页 Origin，防浏览器跨站/DNS Rebinding）；`Host` 必须匹配当前有效绑定地址与端口（环回模式允许 `localhost` / `127.0.0.1` / `[::1]`）。
- **10 个只读诊断工具（`ReadOnly` & `ReadWrite` 均可用）**：
  1. `get_app_status`：应用版本、OS、FFmpeg 状态、脱敏配置摘要（白名单 DTO，无明文密钥）、`active_task`、`auto_advance`、任务计数、MCP 权限模式。
  2. `query_logs`：查询 `memory | file | both` 日志（按 `event_id` 去重），支持 `level`、`task_id`、`keyword`、`since_id`、`limit`（上限 500），返回 `dropped_count` 与脱敏条目。
  3. `list_tasks`：合并内存任务表与磁盘可恢复/已完成任务目录，分页返回摘要（`limit` 上限 100）。
  4. `get_task_detail`：指定 `task_id`（内存 ID 或磁盘目录名），返回脱敏白名单化的 `manifest` 摘要、区域配置、任务设置与各区域批次统计（成功/失败/待跑批数及失败行索引，不倾倒全量 frames 数组）。
  5. `get_pre_ocr_diagnostics`：按 `task_id` + `region_index` 读取 `pre_ocr_decisions.jsonl` / `dedup_decisions.jsonl` / `vad_segments.json`，返回分组聚合统计 + 按 `verdict` / `frame_id` / 时间区间分页明细（跳过损坏半截尾行）。
  6. `read_task_results`：按 `task_id` + `region_index` 分页读取 `results.jsonl`（支持仅看失败批/指定批号范围）或分段读取已导出的 `.srt` 文本（单次上限 64 KiB）。
  7. `extract_frame_preview`：提取指定任务的关键帧（按 `task_id` + `region_index` + `frame_id`）或外部合法视频的指定时间戳画面，缩放到最大宽 `1280px` 的 JPEG 并以 MCP 原生 `image` content block 返回（同时附带分辨率与时间戳元数据）。
  8. `probe_video`：探测外部合法视频路径的元数据与字幕轨。
  9. `load_subtitle_file`：解析合法 `.srt/.ass/.vtt` 文件并分页返回 cues，同时返回文件 `revision`（SHA-256）供后续保存乐观锁校验。
  10. `spellcheck_subtitles`：使用本地词典执行拼写检查（不触发联网或 VLM）。

### 3.4 切片 4：业务控制/写入工具与幂等限流

- 所有控制/写入工具统一要求 `access_mode == ReadWrite`（`ReadOnly` 模式下直接返回结构化权限错误，并在 `tools/list` annotations 中明确标注 `readOnlyHint` / `destructiveHint`）。
- **6 个控制/写入工具**：
  1. `auto_detect_roi`：对外部合法视频执行自动框选或锚点行检测（加独立计算并发信号量 + 超时限制，默认 60s，超时触发取消标志）。
  2. `preview_ocr_frame`：单帧 VLM 试识别（消耗 1 次 API，加并发限制与 60s 超时，完成后写入脱敏诊断日志）。
  3. `start_task`：校验参数与路径安全策略后立即入队并返回 `task_id`（不阻塞等待整片跑完）；支持可选 `idempotency_key`（内存保留最近 200 条键值与参数指纹：同键同参幂等返回原 `task_id`，同键异参拒绝并返回冲突错误）；返回明确标注对全局队列 `auto_advance` 的影响。
  4. `control_task`：支持 `action: pause | resume | cancel`，全部走 `TaskService` 原子状态机，返回最新任务状态与全局队列状态（`active_task`、`auto_advance`）。
  5. `export_text_subtitle`：导出内封文本字幕轨（受写入路径策略约束，默认禁止覆盖）。
  6. `save_subtitle_file`：保存校对后的字幕（强制扩展名白名单、路径安全检查、覆写已有文件必须匹配 `expected_revision`，原子落盘并返回新 `revision`）。
- **并发与资源保护**：
  - 独立重型同步工具并发信号量（如最多 2 路并行 `auto_detect_roi` / `extract_frame_preview` / `preview_ocr_frame`），避免与桌面主任务抢占解码器与内存，同时保证只读诊断与 `control_task` 永不被阻塞。

### 3.5 切片 5：`McpServerManager` 生命周期、网卡选择与前端设置页

- **持久化配置结构（`McpSettings` 挂入 `Settings`，全部 `#[serde(default)]`）**：
  - `enabled: bool`（默认 `false`）
  - `bind_mode: McpBindMode`（`LocalOnly` 默认 `127.0.0.1` | `InterfaceIp { ip: String }` 精准绑定选定网卡 IP）
  - `port: u16`（默认 `37421`，校验 `1024..=65535`）
  - `access_mode: McpAccessMode`（`ReadOnly` 默认 | `ReadWrite`）
  - 注意：**`auth_token` 独立持久化于 `<app_config_dir>/mcp_token`（Unix `0o600`）**，不混入普通 `Settings` DTO 广播；前端仅通过专用 IPC `get_mcp_token` / `rotate_mcp_token` 按需获取或重置，从根源防止普通设置加载/日志泄漏 Token。
- **`McpServerManager` 串行生命周期管理**：
  - 维护 `desired_config` 与 `effective_config`，状态枚举：`Disabled | Starting | Running | Stopping | Failed`，记录实际监听地址与最近错误；
  - 变更策略：
    - 仅改 `access_mode` 或重置 Token：直接原子替换 `McpAuthSnapshot` 即时生效，不重启监听；
    - 停用、降权或重置 Token：优先撤权，失败不静默恢复旧权限；
    - 变更绑定 IP / 端口：先校验并尝试预绑定新 `TcpListener`（若换 IP 或端口），成功后再平滑切换并停止旧 listener；失败时清晰回报错误与当前真实运行状态；
    - 应用退出 `RunEvent::Exit`：`shutdown_and_wait(3s)` 优雅停服（**不取消**已入队的 OCR 业务任务），随后 flush 日志。
- **前端 UI（[SettingsDrawer.tsx](file:///home/wxkk/paseo/ocr/apps/desktop/src/components/settings/SettingsDrawer.tsx) + [TopBar.tsx](file:///home/wxkk/paseo/ocr/apps/desktop/src/components/TopBar.tsx)）**：
  - 设置抽屉新增可折叠分组「**MCP 服务**」（`McpSection.tsx`），采用**独立本地草稿 + 显式「应用」按钮**（不进入 300ms 自动防抖保存）；
  - 监听地址选择器调用后端 `list_network_interfaces` 自动列出 `127.0.0.1 (仅本机)`、检测到的 Tailscale IP（`100.64.0.0/10` 标注「Tailscale 推荐」）、以及私网局域网 IP（选中普通局域网 IP 时明确展示明文 HTTP 安全提示，建议优先 Tailscale 或 HTTPS 代理）；
  - 权限模式切换（`仅只读诊断` / `诊断 + 业务控制`）；
  - Token 区：掩码显隐、复制 Token、行内二次确认「重置 Token」；
  - 配置复制区：提供「复制连接配置（不含密钥占位符）」与「复制含 Token 配置（提示含敏感密钥）」两种按钮，自动填入当前有效监听 URL；
  - `TopBar` 在 MCP 处于 `Running` 或 `Failed` 时显示轻量状态药丸（如 `MCP · 本机` / `MCP · 远程` / `MCP · 异常`），点击直达设置抽屉「MCP 服务」分组。

---

## 4. 实施切片与验收门禁

| 切片 | 范围 | 核心验收标准 |
|---|---|---|
| **切片 1** | 持久化日志、动态脱敏、轮转、panic hook、退出 drain | 密钥热更新前后零泄露、高并发日志不死锁、轮转与磁盘写错降级单测全绿 |
| **切片 2** | `EventSink`、`TaskService`、`Cancelled` 状态与前端展示、`McpPathPolicy` | 无 GUI 集成测试覆盖 `pause`/`resume`/`cancel` 竞态、路径穿越/黑名单/扩展名/乐观锁全绿 |
| **切片 3** | `axum` MCP 传输层、鉴权中间件、`2025-06-18` 握手与 10 个只读诊断工具 | 覆盖鉴权、常量时间、Origin/Host、协议版本、图片返回与 JSONL 容错集成测试全绿 |
| **切片 4** | 6 个业务控制/写入工具、幂等键、并发限流与超时取消 | 覆盖 `ReadOnly` 拦截、`idempotency_key` 幂等/冲突、`expected_revision` 并发冲突单测全绿 |
| **切片 5** | `McpServerManager`、独立 Token 存储、网卡检测、前端 `McpSection` + `TopBar` 徽章 | 前端单测 + 全仓 7 项 CI 门禁全绿 + 真实 HTTP 客户端端到端握手调用验证 |
