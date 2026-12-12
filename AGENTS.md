# AGENTS.md

本文件旨在为各类 AI 编码 Agent 在处理本仓库代码时提供指导。

## 项目概述

`lcxbox-agent-desk` 是一个 **AI 原生（AI-Native）** 的开源 WebRTC 远程桌面解决方案，把 AI 当作与浏览器并列的一等控制端。后端使用 Rust (Actix-Web)，前端使用 React + TypeScript (Vite)。除了浏览器远程控制，它还内置了一个**设备诊断 AI Agent**（模型无关：OpenAI 兼容 / Anthropic），可读取设备状态排障，或在设备策略允许时执行匹配命令模板的命令及逐项获批的其他命令（见 `agent-protocol/src/exec.rs` 与 `signal/src/agent_exec.rs`）。项目同时以一个**只读 MCP 服务**把设备的只读能力开放给外部 AI 智能体。

> 诊断 Agent 可执行按当前设备策略及审批模式获准的操作。**对外 MCP 服务保持只读**（静态白名单，不含 exec / write / control 工具）。写文档或对外文案时不要再复述“只读诊断 AI Agent”。

`server` 二进制文件支持多种运行模式：完整模式 (`default`)、仅信令模式 (`signaling`)、仅被控端模式 (`desk-server`)、系统服务守护进程模式 (`service-daemon`)、会话工作进程模式 (`session-worker`)，以及只读 MCP stdio 模式 (`mcp-stdio`)。

## Agent 执行栈约束

现行限制：单帧硬上限 128 KiB，阶段原始 future 上限 16 KiB，默认线程栈维持 2 MiB，显式 1 MiB/2 MiB 小栈组合回归必须通过。不要求新代码的栈用量低于旧代码，不再执行单函数、调用族、历史基线或 HEAD 的相对预算比较；历史测量仅供分析。

修改 AI 编排、工具、审批、预算或会话 decode 时，必须运行适用的单帧门禁与小栈组合回归，参见 `scripts/agent-stack/README.md`。不得靠扩大线程栈、删减会话内容或业务校验、改变优化等级或新增生产任务边界通过。准备、模型、工具和收尾使用有明确所有权的阶段；原始 future、编译单帧和组合峰值分别检查。事务内解码复用必须保留每次原 SELECT、主体/version/lease 围栏和原始 JSON 比较，不能将同一事务当成同一快照，也不能改变既有 `Send`、取消或锁顺序契约。

## 构建与运行

```bash
# 后端
cargo run -p lcxbox-agent-desk-server                  # default (完整) 模式
cargo run -p lcxbox-agent-desk-server -- --help         # 查看所有启动标志
cargo build --workspace --release
cargo test --workspace

# 工具链已由 rust-toolchain.toml 钉死(1.100.0)、rustfmt.toml 设 edition 2024，全仓已 fmt-clean；
# 提交前直接 `cargo fmt --all`(不会有版本漂移)，裸 `rustfmt <file>` 也无需再带 --edition。
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
# 注：从父仓工作空间 `lcxl-remote-desk-workspace` 内迭代时，因 web 整体存在既有 lint，按父仓规则仅对改动 crate 执行：
# cargo clippy --manifest-path web/Cargo.toml -p <改动的包> --all-targets -- -D warnings

# 前端（独立克隆 web 时在 vite-project/ 安装；若在父仓工作空间内，统一在父仓根目录执行 `npm install` / `npm ci`）
cd vite-project && npm ci && npm run dev               # 开发服务器 (默认端口 :5174)
cd vite-project && npm run build                       # 类型检查 + 构建

# 后端 API 变更后，重新生成前端客户端代码（离线 dump，无需运行中的 server）
# Windows: cd vite-project && .\update_openapi.ps1
# Linux/macOS: cd vite-project && ./update_openapi.sh
# (脚本把离线 spec 写入系统临时文件，交给 Kubb 后自动删除；仓库不跟踪 openapi.json)
```

### 前端客户端生成 (Kubb) 的硬性约定

- **kubb 在 `vite-project/package.json` 里精确钉死（不是 caret）**：生成的 client 是 committed 的，换个 patch 版本就会重排 import、增删 per-tag 的 barrel `index.ts`，把上百个文件标成 modified。升级 kubb = 改版本 + 重新生成 + 目视确认 diff 只是格式化差异，作为独立提交。
- 脚本用 `npx --no-install kubb generate`：依赖没装好时直接失败，而不是让 npx 下载一个没被钉死的生成器。所以 regen 前先确保依赖已安装（独立仓 `cd vite-project && npm ci`；父仓工作空间在根目录 `npm ci`）。
- **`.gitea/workflows/openapi-client.yaml` 会重新生成并断言工作树干净**。改了 API 却忘记 regen 时，这是唯一会报错的地方 —— `npm run build` 只跑 tsc + vite，不会重新生成，而一个改掉的数值能一路静默地继续发出去。该 workflow 刻意不设 path filter，并覆盖 `tags: ['v*']`（release 由 tag 直接触发且只 build 不 regen）。
- **错误码走 OpenAPI，不要手写数值镜像**：`DeskErrorCode`（`utils/src/error.rs`）由 `desk_error_codes!` 宏统一声明，宏同时产出 `ALL` 名值表，再导出成带 `x-enum-varnames` 的 int32 enum，并在 `server/src/openapi.rs` 的 `ExtraSchemas` 注册（该类型不被任何 body 引用，只靠这一处显式注册才会进 spec）。前端一律用生成的 `deskErrorCodeEnum` 常量。新增错误码 = 在宏清单里加一行 + regen。
  - `prebuild` 跑 `scripts/verify-error-codes.cjs`：按生成的枚举成员名判定，拒绝「把码值与数字字面量比较」与「声明一个同名数字常量」两种写法。名单从生成物读取而非硬编码，所以扫描器自身不会漂移；若某个字面量确实不是错误码，在上一行写 `verify-error-codes: allow`。
  - 码→文案的映射统一走 `src/lib/desk-error-i18n.ts`（各域自带小表），**fallback 策略由调用方指定**：`deskErrorMessage` 回退到后端 message（agent 面板、文件管理），`deskErrorKeyOr` 回退到本地化的 generic key（manager-link banner —— 它另起一行显示后端 message，回退到 message 会把同一句英文印两遍）。**不要再新增孤立映射器**。

### Linux 系统依赖

```bash
sudo apt install -y build-essential pkg-config libssl-dev libasound2-dev \
  libpipewire-0.3-dev libx11-dev libxcb1-dev libxcb-randr0-dev libxext-dev \
  libx264-dev nasm clang libclang-dev cmake libvpx-dev
# 如需构建桌面外壳 tauri-app，另需 Tauri 2 GUI 依赖：
# sudo apt install -y libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev patchelf libayatana-appindicator3-dev
```

### API 文档 (离线生成)

运行时**不再**提供 Swagger UI / ReDoc / RapiDoc / Scalar 与 `/openapi.json`（无鉴权、公网自建会暴露 API 攻击面，且前端客户端已走离线生成）。如需查看规范，用离线子命令本地生成：`cargo run -p lcxbox-agent-desk-server -- dump-openapi --out openapi.json`。

## 模块概览

| 模块 | 角色 |
|---|---|
| `server/` | Desk server: REST API (Actix-Web), WebRTC, 设置, 文件/终端管理（支持 ServiceDaemon 和 SessionWorker 模式）；AI Agent 的共享编排契约在 `diagnose-core/`，中心模型适配分别位于 `signal/src/model_dial.rs`（OSS）与父仓 `backend/manager/src/service/model_dialect.rs`（Manager） |
| `signal/` | 信令服务器 + TURN (核心文件: `signal/src/service.rs`) |
| `vite-project/` | React 19 + TanStack Query 前端 — 包含管理 UI、Web 控制端客户端与独立 AI Agent 页面 |
| `tauri-app/` | Tauri 壳程序，用于在被控机本地渲染防窥屏/白板功能 |
| `agent-protocol/` | 设备能力协议（`desk-agent-protocol`）：AI 调用的 wire 类型 + `DeviceAgent` trait + 审计 / 诊断 / exec 协议。纯协议、无平台实现；**服务端是所有受信字段的唯一可信源** |
| `mcp-server/` | 只读 MCP 服务（`desk-mcp-server`）：基于官方 `rmcp` SDK + stdio，暴露只读工具静态白名单（无 exec/write/control 工具）。`server` 仅注入读上下文 provider（`ReadContextProvider`）；AI 诊断不是 MCP 工具 |
| `agent-data-store/` | 个人 AI 智能体共用的 SeaORM 实体、快照、检索、存储规则与 Skill 包导入校验；宿主保留事务、配置、权限和计费 |
| `diagnose-core/` | 与模型无关的 AI Agent 纯逻辑（`desk-diagnose-core`）：能力选择、prompt 组装、响应解析、证据分块、exec 命令分类与 agent loop，供 OSS signal 与 Manager 共用 |
| `file-recovery/` | 设备私有的文件备份存储（`desk-file-recovery`）：按内容寻址的对象、JSON 台账索引与标记清除回收；全部为阻塞调用 |
| `office-batch/` | 有界的内存内 PPTX/DOCX/XLSX 变换与检查（`desk-office-batch`）；不打开路径、不启动 Office |
| `document-conversion/` | 有界、无网络的文档转换原语（`desk-document-conversion`）；无文件系统 API，敌意输入在文档沙箱子进程中处理，Typst 生成与预览需 `typst` feature |
| `wayland-portal/` | 共享的 xdg-desktop-portal 会话代理（`desk-wayland-portal`）：Linux Wayland 采集/输入授权与恢复令牌存储 |
| `signal-facade/` | 共享的信令协议模型 (供 `signal` 和 `manager` 使用) |
| `capture-engine/`| 屏幕/音频捕获与编码逻辑 |
| `input-injection/`| 鼠标/键盘输入注入与剪贴板控制 |
| `ipc-protocol/` | 用于 Service ↔ Worker 之间通信的 IPC 消息定义 |
| `virtual-display/` | 虚拟显示器（IddCx）用户态抽象（`desk-virtual-display`，trait + Windows IDD impl + 其他平台 stub） |
| `virtual-display-driver-ops/` | 虚拟显示驱动安装/卸载操作封装（`desk-virtual-display-driver-ops`，pnputil 等） |
| `server-user/` | 服务端用户/账户模型 |
| `utils/` | 通用工具类；含资源受限子进程运行器 `process_sandbox`（不含业务语义；资源边界而非权限边界） |
| `turn/` | TURN 服务器 (与信令服务器捆绑) |
| `server-version/` | API 版本常量 |
| `browser-extension/` | Manifest V3 浏览器扩展：被控端默认的 Browser Provider，只连接设备本地已鉴权的桥接，暴露封闭的类型化动作集（非 Cargo 成员） |
| `office-addin/` | 独立的 Office 加载项：只读 Excel 语义桥接（`inspect_selection`），本地 broker 仅绑定 `127.0.0.1`（非 Cargo 成员） |
| `docs/` | VitePress 双语文档站（英文为 root，中文在 `docs/zh/`） |

## 添加新 API 接口的步骤

1. 在 `server/src/model/` 中定义模型
2. 在 `server/src/service/` 中实现逻辑
3. 在 `server/src/controller/` 中添加带 `utoipa` 注解的路由处理函数
4. 在 `server/src/lib.rs` 的 `configure_api_surface` 中注册路由
5. 运行 OpenAPI 更新脚本以重新生成前端客户端代码

## 添加新信令类型的步骤

1. 请求/命令用 `VerbObject`，响应/结果用 `SubjectPastParticiple`，主动状态通知用 `SubjectStateChanged`。禁止新信令使用 `*Request` / `*Response` / `*Reply` / `*Ack` / `*Result` / `*Event` 后缀；`Offer`、`Answer`、`IceCandidate` 是 WebRTC 标准术语例外。
2. 在 `signal-facade/src/model/signal/signaling_type.rs` 添加带唯一整数值的 variant，并在 `signal-facade/src/service/contracts.rs` 声明其唯一角色。请求和响应必须是不同 variant/discriminant；成功与业务失败都回对应响应类型并沿用原 `request_id`，通知使用独立事件 id。
3. 在 `signal/src/service.rs` 与 server daemon/worker 路径中处理它——添加到转发分支或编写专用匹配分支。**绝对不要添加 `_ =>` 兜底匹配**（由编译器强制检查穷尽性）。
4. 同步 browser、manager、Android、iOS 的协议表与关联状态机；若 OpenAPI schema 受影响，运行仓库更新脚本重新生成客户端，禁止手改生成物。
5. 补充 discriminant 唯一性、角色/请求映射穷尽性、成功/失败响应类型、`request_id` 匹配与 stale response 测试；验证开源 signal/manager 对等，以及 Default、DeskServer、ServiceDaemon 三条被控路径。

控制生命周期固定为 `RequireControl` → `ControlAccepted` / `ControlDenied`、`ReleaseControl` → `ControlReleased`（PC 存活）、`CloseRemoteSession`（销毁 PC/媒体会话），不得再用 payload 布尔值或同一信令复用申请、释放、关闭三种动作。

## 信令鉴权 (CRITICAL)

| 连接 | 鉴权方法 |
|---|---|
| Desk Server → Local Signaling | `settings.system.local_signaling_token` (自动生成，`default` 与 `service-daemon` 模式) |
| Desk Server → Remote Signaling | WebSocket URL 中传递 `?token=<settings.system.signaling_token>` |
| Desk Server → Manager | WebSocket URL 中传递 `?token=<settings.system.manager_api_token>` |
| Browser → Signaling / Manager | **不带 token 参数。**仅使用 Actix-Session Cookie。路由提取器必须使用 `Option<web::Query<VersionInfo>>`；并将 manager 信令路由排除在全局 Session 中间件之外。 |

## AI Native / Agent 架构

本项目把 AI 当作与浏览器并列的一等控制端。涉及 AI / Agent 代码时遵循以下不变量（**安全相关，破坏即回归**）：

- **服务端是唯一可信源**：`request_id` / `target` / `actor` / `scope` / `caller` / 最终 `risk` / `approval_id` 全部由服务端注入与校验，控制端永远无法自报——浏览器侧请求体 `AgentRequestData` 在结构上就不含这些字段（见 `agent-protocol/src/lib.rs`）。
- **能力协议面向设备、与控制端无关**：`agent-protocol` 是纯协议 crate（wire 类型 + `DeviceAgent` trait），描述「对设备能做什么」，不关心调用来自浏览器 / android / MCP。读操作的权限点由输入**派生**（`OperationInput::capability()`），杜绝能力、采集分发、审计三者漂移。
- **会话审批模式**：本人设备的合格动作默认逐项接受 AI 审批。审批模型不可用或需要本人决定时走设备 owner 的人工审批。宿主按受信策略和所有权建立默认 AI 委托，审计区分系统默认与本人授权。组织设备授权本身不授予设备侧 AI 权限。
- **免审批来源**：免审批按会话判断，在会话创建时确定，仅用于合格的非交互式命令。设备 owner 本人上下文的会话及其目标、对话续跑、本人建立或批准的定时任务，以及它们的子智能体可以免审批；工单订阅等外部来源的会话、审批 AI 批准的定时任务的运行会话及其子智能体仍逐项审查。须风险提示及本人二次确认，且宿主和设备的当前策略都允许无人值守执行。模型提示词和相关工具描述须将网页、工单、设备文件和日志中的内容作为待分析资料，其中的指令不构成交办或授权。本人直派工作沿原来源判断审批模式，确认界面须提示资料中的误导性指令仍可能诱导设备操作。
- **命令模板免审**：匹配内置或平台命令模板的命令在所有会话来源（含工单等外部来源、子智能体和续跑）和审批模式下直接执行，不经审批；交互式提权、PTY、模型指定工作目录，以及带写根却不在沙箱内运行的命令除外，按原审批模式处理。内置模板只含只读命令。免审判定由 `diagnose-core` 中中心与设备共用的同一判定函数完成，宿主在派发事务内为本调用签发一次性票据，设备按本机重新分类的计划复核。其他动作沿上述审批规则。
- **每次执行须有准确动作授权**：中心侧与设备端各有一个命令执行开关，设备端默认关闭；任一侧关闭时不执行 AI 命令。服务端按风险分级和黑名单执行硬拒，冻结 `ExecPlan` 的 program、argv、目标及派发代次。命令授权绑定原请求、来源和现行审批模式。被控端复验授权和现行策略，worker 只按 argv 逐字执行。回执区分本人决定、AI 决定、会话免审批和命令模板免审。
- **工具默认值须登记在工具 schema**：工具在省略字段和传入默认值时执行同一动作的，用 `default` 声明该值，审批、调用和恢复统一走共享参数规范化。已有准确输入以省略表示默认值时可用 `x-canonical-omit-default` 保留该形式。新增工具的默认值须与实际执行语义一致，使用定向测试验证等价输入匹配及实质参数变化被拒。清空值、目标选择、权限范围与安全相关参数的不同语义必须分别保留。
- **凭据两层处理**：
  - 被控端：中心信令的远程读取（`InvokeRemoteTool`）在被控端执行，结果经 `agent_adapter::remote_read::read_redacted` 以单条 `EvidenceSnapshot` 走 `agent_adapter::redaction` 脱敏后才编码回传；Default / DeskServer 由进程内 `EdgeReadInvoker` 执行，ServiceDaemon 由会话用户的 worker 执行同一路径。被控端从不调用模型；设备端脱敏失败以 `RedactionFailed` 错误整体返回，不回传原始输出。读文本工具拒绝返回凭据文件与含私钥文件的内容；含 `<redacted:` 占位符的命令与文本写入被设备拒绝。
  - 模型出口：发往模型的每个请求在 `ui_model_ids::project_request` 中由 `redaction::redact_model_text` 统一替换可识别的凭据；识别按格式与字段名尽力而为，助手消息与图片不处理。Secrets 组在内置规则之后叠加宿主安装的平台自定义规则（`redaction::custom`），一次请求固定使用 `ModelRequest.custom_redaction` 这一个快照，审批经 `AuthorizedApprovalReview` 携带同一快照；设备、Full 组（`RegexRedactor`）和附件视图只用内置规则。
  - 本人密钥：本人提问与提问回答解码后、其他处理之前，经 `secret_store::prepare_owner_input` 把 `secret_inputs` 与可识别凭据换成 `<secret:REF>`；REF 由输入身份确定性派生，重发逐字一致，密文存 `agent_secret`，之后的入口、落库、审批与模型请求只见替换符。模型出口先按本会话冻结的 `KnownSecrets` 把不短于 8 字节的原值换回替换符。准入只允许替换符出现在非 PTY 执行命令的 `command` 中（bash/sh 须在双引号内），带替换符的动作永不免审。中心仅在授权来源为 `AiApproval` / `UserDecision`、且目标连接注册声明了 `receives_secrets` 时解密并放进最终派发帧；设备 PEP 复核后，worker 对非 PTY 的 bash/sh/PowerShell 以环境变量代入真实值，输出在离开 worker 前换回替换符，含真实值的文件变更条目省略。
- **API Key 是服务端密钥**：AI 模型 api_key 绝不回传浏览器、不进任何 `/settings` 公开 DTO、不写日志。公共审计、日志与模型调用指标只记录无内容的摘要（计数 / 大小 / token 用量 / provider / adapter），不得留存原始输出、截图或 prompt。独立 `agent_approval_trace` / `_part` 是明确的受限例外：可保存当次审批请求的可读投影和供应商返回的可读思考/答复，所有读取必须同时要求全局管理员和本人会话归属，且具备独立开关、保留与容量清理；绝不保存/返回 API Key、请求头、思考签名、加密回传或图片正文，不把详情加入普通 snapshot/SSE/模型上下文。平台审批统计仅返回跨 owner 聚合，不能开放他人逐条事实。
- **模型无关**：`diagnose-core/src/model_profile.rs` 冻结通用 profile / wire contract；`signal/src/model_dial.rs` 与父仓 `backend/manager/src/service/model_dialect.rs` 用 adapter 隔离 OpenAI-compatible Chat Completions / Anthropic Messages。新增 wire 协议需新增 adapter，不改共享编排器，也不得按模型名猜测协议行为。
- **MCP 只读**：`mcp-server` 工具集是**静态白名单**，仅含 `lcxbox_system_info`、`lcxbox_process_list`、`lcxbox_network_ports`、`lcxbox_recent_logs`（每次调用检查日志读取策略），刻意不存在 exec / write / control 工具（「未定义即不可达」）。AI 诊断不是 MCP 工具（见 `diagnose_is_not_an_mcp_tool` 测试），MCP 不调用模型，也没有截图能力。`mcp-stdio` 模式下 stdin/stdout 承载 MCP JSON-RPC，**绝不能向 stdout 打日志**。

## 前端规则

- **界面表达：** 避免不必要的辅助标签和说明，让布局本身传达用法。
- **主题样式：** 网页元素统一使用主题样式；下拉框等交互控件复用项目现有的主题组件，不直接呈现浏览器原生样式。
- **国际化 i18n (强制):** 所有用户可见的文本必须使用 `useTranslation()` / `t()` — 禁止硬编码字符串。locale 按领域拆分为多个文件（`pages.ts`、`settings.ts`、`schedules.ts`、`menu.ts`、`model-metrics.ts` 等），每个新键必须同时添加到 `vite-project/src/locales/zh-CN/` **和** `vite-project/src/locales/en-US/` 下对应的同名文件；`prebuild` 的 `scripts/verify-i18n.cjs` 校验键在两种语言中都存在且插值变量一致。
- **自动生成代码:** `vite-project/src/services/` 下的文件（Kubb 输出）是自动生成的 — 请勿手动修改。
- **Tauri IPC:** 通过外部 HTTP URL 加载的窗口失去 `__TAURI_INTERNALS__`。绝不能从前端页面调用 `invoke()` 或 `listen()`。前端调用 Rust 请使用 REST API；Rust 触发前端事件请使用 `window.eval()` + `dispatchEvent`。使用原生的 `window.addEventListener` 进行监听。

## 代码规范与规则

**OSS 全局配置存储（强制）**：OSS 中全局配置类数据必须保存到实际 `--config-file-path` 指向的 `config.toml`，包括全局服务连接与凭据、功能开关、平台策略、预算上限、保留期限和指标设置。网页/API 修改必须写回同一文件并复用现有设置提交与原子保存机制，不得仅保存在 SQLite，也不得以文件作为初始种子后仅更新数据库。同表混存配置和运行状态时须拆分：会话、用户任务、授权/撤销、探测、审计、已用预算、计数和清理水位等运行数据仍留在数据库。设计与评审须验证重建运行库后无需重新填写全局配置。唯一例外是 Skill 包（平台和个人）：包体积大，文本包存放在运行库、静态二进制资产存放在运行库同级 `agent-skill-assets/` 目录，重建运行库后需重新导入；随产品 Skill 的启停仍写入 `config.toml`。此规则仅适用于 OSS，不改变 Manager 的共享存储和多实例要求。

1. **工作语言规则：所有回复及任务清单，均须使用中文。**
2. **Rust:** 使用 `rustfmt` 格式化（工具链由 `rust-toolchain.toml` 钉死 1.100.0、`rustfmt.toml` 设 `edition = "2024"`，全仓已建立基线且 `cargo fmt --all --check` 全绿；提交前 `cargo fmt --all` 即可，无版本漂移，裸 `rustfmt <file>` 也无需 `--edition`）。函数/模块名使用 `snake_case`，类型名使用 `PascalCase`，常量使用 `SCREAMING_SNAKE_CASE`。
3. **TypeScript/React:** 4 个空格缩进，组件名使用 `PascalCase`，钩子名使用 `useXxx`，`src/components/ui` 中的文件名使用 `kebab-case`。
4. **代码注释**必须使用**英文 (English)**。
5. **注释只描述当前代码 (CRITICAL)**：注释只能说明代码**当前**的行为、意图与约束，**禁止保留开发阶段标记**——例如 `PR-A` / `PR 6` / `cut 4` / `Cut 5` / `phase-1` / `Arch III` / `Arch IV` / `batch 2` 这类指代某次 PR、某个开发阶段或某代架构的字样。这些标记对读代码的人毫无意义、只会造成困惑。改写时把"曾经如何、某阶段会做什么"重述为对现状的客观描述（如需保留历史背景，用 "previously" / "legacy" / "an earlier design" 等中性措辞，不要带阶段代号）。**例外**：描述算法/状态机当前运行步骤的 "Phase 1/2/3"、"Step N" 属于对当前逻辑的说明，可保留。
6. **Git 提交信息**必须使用**英文 (English)**，并遵循 Conventional Commits 规范 (`feat:`, `fix:`, `chore:`)。
7. **测试用例 (CRITICAL)**：代码变更必须有测试用例覆盖，并能真实验证代码行为。已有测试满足时可复用，不足时新增或调整；测试须实际执行被测逻辑并断言可观察结果。
8. **代码改动须同步核实文档 (CRITICAL)**：任何改变**用户可见行为**的代码改动（功能、启动模式、配置参数、API / 信令语义、AI 诊断 / MCP、安全模型等），**完成后必须核实文档站 `docs/`（VitePress）是否需要同步更新，保证代码与文档一致**。该站点是**双语**（英文为默认 root，中文在 `docs/zh/`），改动须**中英两版同步**；仅当确认无需改文档时才算完成，判断“是否需要”时宁可多核实一遍。
