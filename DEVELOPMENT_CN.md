# 开发指南

[English](DEVELOPMENT.md)

本文档提供 LCXBOX Agent Desk Web 项目的完整开发指南，包括环境配置、开发流程、API 文档和代码规范。

## 目录

- [环境要求](#环境要求)
- [快速开始](#快速开始)
- [开发配置详解](#开发配置详解)
- [API 文档](#api-文档)
- [开发指南](#开发实操指南)
- [代码规范](#代码规范)
- [调试技巧](#调试技巧)
- [镜像构建与部署 (Docker)](#镜像构建与部署-docker)
- [命令行参数](#命令行参数)
- [常见问题](#常见问题)
- [贡献指南](#贡献指南)

## 环境要求

### 技术栈

#### 后端

- **语言**: Rust (Edition 2024, Rust 1.100.0+)
- **Web 框架**: Actix-Web 4.11
- **WebRTC**: webrtc-rs 0.17
- **会话管理**: Actix-Session with Cookie
- **日志**: `tracing` / `tracing-subscriber` / `tracing-appender` / `opentelemetry`（`env_logger 0.11` 仅保留在 `utils`）
- **配置管理**: config 0.15 (TOML)
- **API 文档**: Utoipa 5（OpenAPI 规范经 `dump-openapi` 离线生成；运行时不提供文档 UI）
- **TURN 服务**: turn 0.17
- **Prometheus 监控**: Prometheus 0.14

#### 前端

- **框架**: React 19
- **UI 组件**: TailwindCSS + Shadcn UI (Radix UI)
- **构建工具**: Vite 8
- **代码生成**: Kubb (OpenAPI to React Query/TypeScript，精确钉死 `4.37.12`)
- **语言**: TypeScript 5.9
- **终端模拟**: xterm.js 5.5
- **状态管理**: TanStack Query (React Query) v5

#### 多媒体处理

- **视频捕获**: Windows (DXGI / WGC), macOS (ScreenCaptureKit), Linux (X11 / Wayland portal + PipeWire)
- **视频编码**: X264 / OpenH264 (H.264)、VP8 / VP9 (libvpx)、AV1 (SVT-AV1 via `shiguredo_svt_av1`)
- **音频捕获**: Windows (WASAPI), macOS (ScreenCaptureKit), Linux (ALSA / PipeWire)
- **音频编码**: Opus (libopus)

### 系统环境

### Rust 开发环境

- Rust 1.100.0 或更高版本
- Cargo (随 Rust 一起安装)

### Node.js 前端开发

- Node.js 22.16 或更高版本（`vite-project/package.json` 要求 `^22.16.0`）
- 前端使用 npm（独立克隆 `web` 时在 `vite-project/` 安装；处于父仓工作空间内时统一在父仓根目录安装）

### Linux (包括WSL)系统依赖

```bash
sudo apt install -y build-essential pkg-config libssl-dev libasound2-dev \
  libpipewire-0.3-dev libx11-dev libxcb1-dev libxcb-randr0-dev libxext-dev \
  libx264-dev nasm clang libclang-dev cmake libvpx-dev
# 如需构建桌面外壳 tauri-app，另需 Tauri 2 GUI 依赖：
# sudo apt install -y libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev patchelf libayatana-appindicator3-dev
```

### macOS 系统依赖

通过 Homebrew 安装（`x264`、`libvpx` 经 `pkg-config` 解析；`cmake` 和 `nasm` 用于本地媒体库构建）：

```bash
brew install pkgconf libvpx x264 cmake nasm
```

Apple Silicon 上需确保 `pkg-config` 能找到 Homebrew 的 `.pc` 文件：

```bash
export PKG_CONFIG_PATH="/opt/homebrew/lib/pkgconfig:$PKG_CONFIG_PATH"
```

此外，`capture-engine` 的 macOS 采集后端使用 `screencapturekit` 8.x，它通过 swift-bridge 在 `build.rs` 中调用 `swift build` 编译一个 Swift 静态库，并通过 `apple-metal` 依赖较新的系统框架，因此编译机需要可用的 `swift`（SwiftPM）、`xcrun` 与 **Xcode 26 / macOS 26 SDK**。发布/CI 构建时继续设置 `MACOSX_DEPLOYMENT_TARGET=13.0` 作为运行底线（屏幕录制还要求应用 `Info.plist` 含 `NSScreenCaptureUsageDescription`，否则触发录屏授权时系统会直接终止 app）。

Xcode 26 改变了 Swift 对 `IOSurface` 的导入形式，`apple-cf` 0.9.3 原版因此无法
编译；仓库暂时通过 `vendor/apple-cf` 固定一行显式 `IOSurfaceRef` 兼容补丁。上游发布
等价修复后应删除本地 Cargo patch。Tauri CLI 已精确钉死在
`tauri-app/package-lock.json`，本地无签名 bundle 验证命令为：

```bash
cd tauri-app
npm ci
npm run tauri build -- --bundles app --no-sign
```

分发构建必须去掉 `--no-sign`，使用可信 Developer ID 身份，并用系统 `codesign` 验证
最终主程序确实携带 Automation entitlement。
tag 发布工作流要求配置 `APPLE_CERTIFICATE_P12_BASE64`、
`APPLE_CERTIFICATE_PASSWORD`、`APPLE_SIGNING_IDENTITY`、
`MACOS_KEYCHAIN_PASSWORD`、`APPLE_ID`、`APPLE_APP_PASSWORD` 和
`APPLE_TEAM_ID`。工作流会以 hardened runtime 分别签名 shell 与 server sidecar，提交 DMG
公证并 staple；缺少凭据、entitlement、有效签名或公证结果都会使发布失败。手动触发的工作流
仍只生成 ad-hoc 签名的打包 dry-run，不能作为可分发产物。

### Windows 系统

- 无需额外依赖，项目通过 Cargo 自动管理

## 快速开始

### 1. 克隆仓库

```bash
git clone <repository-url>
cd lcxbox-agent-desk-web
```

### 2. 后端开发

#### 配置服务器

首次启动后编辑当前平台统一 profile 中的 `config.toml`；也可在开发命令中用 `-c, --config-file-path <PATH>` 显式选择一个测试 profile：

```toml
[system]
enable_ipv6 = true            # 是否启用 IPv6
port = 8081                   # 服务器端口
listen_addr_ipv4 = "0.0.0.0"  # IPv4 监听地址
listen_addr_ipv6 = "::"        # IPv6 监听地址

[log]
log_level = "info"            # 日志级别 (error/warn/info/debug/trace)
traceback = true              # 是否启用 Rust 错误回溯

[user]
login_user_name = "admin"     # 登录用户名
# 首次访问初始化页面时设置登录密码。

[turn]
realm = "localhost"           # TURN 域
enable_turn = true            # 启用内置 TURN/STUN 服务（默认 true，需配置 interfaces 才对外中继）
relay_min_port = 50000        # 中继端口范围下限
relay_max_port = 50050        # 中继端口范围上限

[desk]
video_fps = 60                # 视频帧率
video_quality = 22            # 编码质量 (0-63，越低越好)
show_mouse = true             # 是否显示鼠标指针
# 编码器默认自动选择；如需固定可设 video_encoder = "VP8" 等

[virtual_display]
enabled = false               # 是否启用虚拟显示器
```

> 实际首次启动会在平台默认 profile 生成包含全部字段的 `config.toml`。默认路径不随 portable、desk-server、service-daemon 等启动模式变化。上面仅列出常用项。

#### 构建并运行服务器

```bash
cargo build --release -p lcxbox-agent-desk-server
cargo run --release -p lcxbox-agent-desk-server
```

或以 debug 模式直接运行（由于 workspace 包含多个二进制目标，需显式指定 `-p lcxbox-agent-desk-server`）：

```bash
cargo run -p lcxbox-agent-desk-server
```

#### 访问 Web 界面

打开浏览器访问：`http://localhost:8081`（或 Vite 开发前端 `http://localhost:5174`）

- 默认 `login_password_hash` 为空，没有预置默认密码；首次访问请在初始化向导页面创建管理员账号与密码。

### 3. 前端开发

#### 进入前端目录

```bash
cd vite-project
```

#### 安装依赖

```bash
npm install
```

#### 启动开发服务器

```bash
npm run dev
```

#### 构建生产版本

```bash
npm run build
```

## 开发配置详解

### 服务器配置（统一平台 profile 的 config.toml）

#### 系统设置 [system]

- `enable_ipv6`: 是否启用 IPv6 支持
- `port`: 服务器监听端口
- `listen_addr_ipv4`: IPv4 监听地址
- `listen_addr_ipv6`: IPv6 监听地址
- `manager_enabled` 省略时允许已配置的 Manager 连接，显式 `false` 断开并保留地址和令牌。
- `auto_start` 控制 Default 模式的登录启动。Windows、Linux 省略该键时保留系统现状，macOS 读取 LaunchAgent 实况。
- `webrtc_ice_disconnected_timeout_secs`、`webrtc_ice_failed_timeout_secs` 默认 5 秒、15 秒，新建连接读取。
- `worker_heartbeat_watchdog_enabled` 默认开启，`worker_heartbeat_timeout_secs` 默认 30 秒。仅系统服务读取，每 5 秒检查一次。
- `ui_readback_initial_delay_ms`、`ui_readback_retries` 和 `ui_readback_batch_budget_ms` 控制[控件状态回读](docs/zh/config/config-toml.md#ui-readback)。daemon 派发时将本机生效值随动作交给 worker，冷启动排队保留原值。更新 IPC 布局时同步升级并重启 daemon 和所有 worker。

#### 日志设置 [log]

- `log_level`: 日志级别 (error, warn, info, debug, trace)
- `traceback`: 是否启用 Rust 错误回溯
- `log_retention_days`: 日志保留天数（默认 7）
- `log_cleanup_threshold_percent`: 触发日志清理的磁盘占用阈值（默认 90）
- `log_cleanup_interval_hours`: 清理任务执行间隔小时数（默认 12）
- `tokio_console_enabled`: 是否启用 tokio-console（需 `tokio_unstable` 构建标志，默认 false）

#### 用户设置 [user]

- `login_user_name`: 登录用户名
- `login_password_hash`: 由宿主设密时生成的 Argon2id 哈希（含随机盐）

#### TURN 服务器 [turn]

- `realm`: TURN 服务器域，用于身份验证。
- `interfaces`: 网络接口配置（`udp` / `tcp` 协议、监听与对外地址）。
- `static_auth_secret`: 静态鉴权密钥。
- `enable_turn`: 是否运行内置 TURN 服务（默认 `true`）；STUN 与 TURN 共用同一组件，由该开关统一控制。
- `relay_min_port` / `relay_max_port`: 中继端口分配范围。
- `default` 和 `signaling` 支持内置 TURN 服务。TURN 设置查询只返回公开字段，密钥轮换单独确认。

#### 桌面设置 [desk]

- `video_fps`: 视频帧率 (默认 60)。降低此值可减少 CPU 和带宽占用。
- `video_quality`: 视频编码质量 (0-63，越低越好，默认 22)。
- `video_encoder` / `audio_encoder`: 可选项，省略时自动选择。视频可选 `X264` / `VP8` / `VP9` / `H264` / `AV1`，音频为 `Opus`。
- `video_device_name`: 指定要捕获的显示器的 GDI 设备名（`\\.\DISPLAYn`）；为空串时由浏览器在首次连接时弹框选择。
- `show_mouse`: 是否在远程画面中捕捉并显示移动的鼠标指针。
- `enable_dirty_rect`: 是否启用脏矩形增量编码。
- `[desk]` 的音视频建议与控制端偏好分开持久化。`display_name` 缺省取主机名，下次信令注册生效。
- 根级 `enable_d3d_debug` 在 Worker 初始化时投影到 Windows DXGI 开关，默认关闭。

#### 编码器覆盖 [encoder_overrides]

只保存要覆盖的字段。例如 `[encoder_overrides.h264_encoder]` 下单独指定 `gop`，码率仍按实际分辨率、帧率和画质计算。各编码器的参数与默认值见 [配置参考](docs/zh/config/config-toml.md)。Worker 从启动配置读取，修改后重启被控端或服务。

#### 虚拟显示器 [virtual_display]

- `enabled`、`exclusive` 和 `prompt_ms` 由 Windows ServiceDaemon 管理，启用前须安装 IddCx 驱动。
- `adaptive_debounce_ms` 和 `adaptive_min_delta_px` 在新会话下发，也用于可调整的物理屏。`adaptive_throttle_ms` 仅限制自动调整虚拟屏，0 关闭节流。

### 开发模式推荐配置

```toml
[log]
log_level = "debug"          # 开发时使用 debug 级别日志
traceback = true             # 启用错误回溯

[desk]
video_fps = 30               # 开发时可降低帧率以减少资源消耗
```

## API 文档

### 访问 API 文档

运行中的服务器不提供 API 文档 UI（Swagger UI / ReDoc / RapiDoc / Scalar），也不提供 `/openapi.json`，公网部署因此不会暴露出一份可被任意访问的 API 清单；前端客户端本来就走离线生成。如需查看规范，用离线子命令在本地生成：

```bash
cargo run -p lcxbox-agent-desk-server -- dump-openapi --out openapi.json
```

前端重新生成脚本使用生成后自动清理的临时规范文件，因此 Git 不跟踪生成的 `openapi.json`。

### API 端点

> 以下列出常用核心端点，完整契约请以离线生成的 OpenAPI 规范（`dump-openapi`）或 [REST API 文档](docs/zh/reference/api.md) 为准。

#### 认证相关

- `POST /api/auth/login`: 用户登录
- `POST /api/auth/logout`: 用户登出
- `PATCH /api/auth/credentials`: 修改用户名 / 密码（挂载在 `/api` scope 下）
- `POST /api/auth/tauri-login`: Tauri 桌面外壳自动登录认证

#### 桌面控制与信息

- `GET /api/server_info`: 获取服务端启动模式、平台与权限信息
- `GET /api/desk/sysinfo`: 获取被控端系统信息
- `GET /api/desk/settings/catalog` 返回当前主体可查看的配置目录。`/system/flags` 与各场景页共用同组读写接口。
- `GET /api/desk/settings` 查询系统设置。`PATCH /api/desk/settings` 只发送变更字段。省略键保留原值，可空字段传 `null` 清除覆盖。
- 在 `/api/desk/settings/` 下，`outbound`、`flags`、`desktop`、`terminal`、`turn`、`log`、`virtual-display` 各自提供 GET 和 PATCH。PATCH 成功返回同组视图。出站连接按目标提交读取时的版本，冲突后核对新地址和草稿，再重新确认。
- `desktop` 的 GET 和 PATCH 响应包含 `image_captures`、`audio_captures`、`video_encoders`、`audio_encoders`。这四个只读列表取自当前构建的捕获后端和编码器工厂，PATCH 的对应单项接受列表中的值或 null。实际设备由工作进程在会话中枚举。
- `POST /api/connection/verify` 区分地址探测、使用输入令牌和使用已保存凭据。最后一种必须已登录且有本机设置权限，只接受目标类型和版本。`signaling` 模式不提供出站探测。
- `GET /api/init/requirements` 指示是否需要 `host` 组。`POST /api/init` 在纯信令模式省略该组，在其他宿主模式提交被控选项及可选的配对 Manager 地址和令牌。

在 web 工作空间执行 `python3 scripts/test-local-settings.py target/debug/lcxbox-agent-desk-server`，可用临时目录和回环端口验证 `signaling`、`desk-server` 的初始化、权限、调优项读写、恢复默认与重启后的版本冲突。

#### 文件管理与传输

- 文件页面建立 `purpose=file_manager` 的持续 signaling 会话。
- 目录浏览和删除分别发送 `ListFiles`、`DeleteFile`，并等待同一 `request_id` 的
  `FilesListed`、`FileDeleted` 响应。
- 上传与下载复用同一会话的 WebRTC `file_transfer_event` DataChannel；不存在文件 REST API。

#### 终端控制

- `GET /api/desk/terminals/{connection_id}`: 列出终端会话
- `GET /api/desk/terminal/{connection_id}`: 建立终端交互 WebSocket 会话

#### WebRTC 信令

- `GET /api/desk/signaling`: 建立 WebSocket 信令连接

#### TURN 服务器

- `GET /api/turn/info`: 获取 TURN 服务器信息
- `GET /api/turn/session/statistics`: 获取 TURN 会话统计
- `GET /api/turn/metrics`: 获取 TURN 统计指标
- `GET /api/turn/usage`: 获取 TURN 用量统计

## 开发实操指南

### 项目架构

项目采用模块化设计，主要分为以下几个部分：

- **server/**: 主服务器应用（支持 `default` / `signaling` / `desk-server` / `service-daemon` / `session-worker` 多种启动模式）
  - **controller/**: 处理 HTTP 请求和路由
  - **model/**: 数据模型定义
  - **service/**: 业务逻辑实现
  - **daemon/** 与 **worker/**: 系统服务守护进程与会话工作进程
- **signal/** 与 **signal-facade/**: WebRTC 信令、中心 AI 编排与信令协议共享模型
- **agent-protocol/** / **diagnose-core/** / **agent-data-store/**: 设备能力/执行协议、跨宿主纯逻辑 AI 核心与个人智能体 SeaORM 存储规则
- **file-recovery/** / **office-batch/** / **document-conversion/**: 文件备份恢复、内存内 Office 转换和 iWork 读取与文档沙箱转换
- **turn/**: TURN/STUN 服务
- **capture-engine/** / **input-injection/** / **ipc-protocol/** / **wayland-portal/**: 屏幕/音频采集编码、输入注入与剪贴板、守护进程 ↔ 工作进程 IPC 与 Linux Wayland Portal 授权持久化
- **virtual-display/** / **virtual-display-driver-ops/**: 虚拟显示器（IddCx）用户态封装及驱动安装辅助
- **vite-project/**: React + Vite 前端应用
- **tauri-app/**: 带界面的桌面外壳（隐私屏 / 白板）
- **browser-extension/**: Chrome Manifest V3 浏览器扩展（非 Cargo 成员）
- **docs/**: VitePress 双语文档站
- **server-user/** / **utils/** / **server-version/**: 服务端用户模型、公共工具类库与 API 版本常量

### 添加新功能

1. **控制器 (Controller)**: 在 `server/src/controller/` 中添加带 `utoipa` 注解的路由处理器
2. **模型 (Model)**: 在 `server/src/model/` 中定义数据结构
3. **服务 (Service)**: 在 `server/src/service/` 中实现业务逻辑

#### 示例：添加新的 API 端点

1. 在 `server/src/model/` 中定义请求和响应模型
2. 在 `server/src/service/` 中实现业务逻辑
3. 在 `server/src/controller/` 中创建带 `utoipa` 注解的路由处理函数
4. 在 `server/src/lib.rs` 的 `configure_api_surface` 中注册新的路由

## 代码规范

### Rust 后端

- Rust 代码遵循 `rustfmt` 格式化（工具链由 `rust-toolchain.toml` 钉死）
- 使用 `cargo clippy` 进行代码检查

运行格式化和检查：

```bash
# 格式化代码
cargo fmt --all

# 代码检查（仅要求改动包自身零告警）
cargo clippy -p <改动的包> --all-targets -- -D warnings

# 运行测试
cargo test --workspace
```

### 前端 (TypeScript/React)

- 4 空格缩进、单引号；组件采用函数式组件 + Hooks 模式；`vite-project/src/services/` 由 Kubb 生成，禁止手改

运行检查、构建与测试：

```bash
cd vite-project

# 类型检查 + 预构建校验（i18n / 错误码 / services / auth 契约 / agent 命名）+ Vite 构建
npm run build

# 单元测试
npm test
```

## 调试技巧

### 后端调试

1. **日志级别**：在 `config.toml` 中设置 `log_level = "debug"` 或 `"trace"`
2. **环境变量**：使用 `RUST_LOG=debug cargo run -p lcxbox-agent-desk-server` 覆盖日志级别
3. **错误回溯**：在 `config.toml` 中设置 `traceback = true`

### 前端调试

1. **开发服务器**：运行 `npm run dev` 启动带热重载的开发服务器
2. **浏览器开发工具**：使用 Chrome/Firefox DevTools 调试
3. **React DevTools**：安装 React 浏览器扩展进行组件调试

## 镜像构建与部署 (Docker)

### 构建生产版本

#### 后端

```bash
cargo build --release
```

生成的二进制文件位于 `target/release/`

#### 前端

```bash
cd vite-project
npm run build
```

生成的静态文件位于 `vite-project/dist/`，在 Docker 构建中会自动复制到 `server/static` 供后端嵌入。

### 镜像开发 (Docker Development)

项目支持通过 Docker 进行容器化部署和开发。

#### 1. 构建逻辑

`Dockerfile` 采用了三阶段构建以优化镜像大小：

- **frontend-builder**: 基于 `node:20-slim`，利用 `npm` 缓存挂载构建前端。
- **rust-builder**: 基于 `rust:1.100.0-bookworm`，安装 C 库依赖，并将前端产物内置到 `server/static` 进行后端编译。
- **runtime**: 基于 `debian:bookworm-slim`，精简运行环境。

#### 2. 构建加速

构建过程使用了 Docker BuildKit 的缓存机制：

- `mount=type=cache,target=/root/.npm`: 缓存 npm 依赖。
- `mount=type=cache,target=/usr/local/cargo/registry`: 缓存 Cargo 注册表。
- `mount=type=cache,target=/app/target`: 缓存 Rust 编译产物。

#### 3. 使用构建脚本

项目根目录提供了 `build_docker.sh` 方便本地构建：

```bash
# 构建默认 Tag (lcxl/lcxl-remote-desk-web:latest)
./build_docker.sh

# 构建后推送到镜像中心
./build_docker.sh --push
```

#### 4. 使用 Docker Compose

推荐开发环境下使用 `docker compose` 进行快速部署验证：

```bash
docker compose up --build -d
```

注意：构建时必须确保本地 Docker 版本支持 BuildKit（脚本已自动设置 `DOCKER_BUILDKIT=1`）。

### 打包分发

完整的应用包括：

- 后端可执行文件（`lcxbox-agent-desk-server` / `lcxbox-agent-desk-tauri`）
- 同级 `static/` 前端静态文件目录（配置默认存于平台标准路径，见 `README_CN.md`）

## 命令行参数

```bash
cargo run -p lcxbox-agent-desk-server -- --help
```

可用参数与子命令：

- `-c, --config-file-path <PATH>`: 显式覆盖统一的平台配置 profile（未传时与启动模式无关）
- `-s, --startup-mode <MODE>`: 启动模式
  - `default`: 默认模式，包含信令和桌面服务器
  - `signaling`: 仅信令模式 (信令 + TURN)
  - `desk-server`: 仅桌面服务器
  - `service-daemon`: 系统服务守护进程（SYSTEM / root），管理会话工作进程
  - `session-worker --pipe <NAME>`: 由守护进程在用户桌面会话中启动的工作进程
- `--prod-frontend` / `--dev-frontend` / `--hidden`: 前端资源来源切换及静默启动（用于开机自启）
- 系统服务管理（Windows / Linux）：`--install-service`、`--uninstall-service`、`--update-service`（仅 Windows）、`--install-path <DIR>`、`--install-idd-driver`
- 一次性子命令：`dump-openapi [--out <PATH>]`、`access`、`reset-password`、`browser-host {register|status|uninstall}`、`ai-input-control`（Linux）与由 Chrome 拉起的 `browser-native-host`

## 常见问题

### 编译错误

**问题**：找不到系统依赖库
**解决**：确保已安装所有必需的系统依赖（参见[环境要求](#环境要求)）

**问题**：Rust 版本过旧
**解决**：在仓库根目录运行 `rustup toolchain install` 安装项目指定的工具链。

### 运行时错误

**问题**：端口被占用
**解决**：在 `config.toml` 中修改 `port` 配置

**问题**：WebRTC 连接失败
**解决**：检查 STUN/TURN 服务器配置，确保网络连接正常。如果是外网访问，请确保信令服务器模式已正确启动并映射了相应端口。

## 贡献指南

欢迎贡献代码！请遵循以下流程：

1. Fork 项目仓库
2. 创建功能分支 (`git checkout -b feature/AmazingFeature`)
3. 提交更改 (`git commit -m 'Add some AmazingFeature'`)
4. 推送到分支 (`git push origin feature/AmazingFeature`)
5. 开启 Pull Request

提交前请确保：

- [ ] 代码通过 `cargo fmt --all` 和 `cargo clippy -p <改动的包> --all-targets -- -D warnings` 检查
- [ ] 前端代码通过 `npm run build` 和 `npm test` 检查
- [ ] 添加了必要的测试
- [ ] 更新了相关文档

### Linux AI 智能体开发

Linux 桌面适配面向已登录的 GNOME Wayland 普通用户会话，使用 system bus 上的 logind、用户 session bus、xdg-desktop-portal 及 GNOME backend、PipeWire 和既有 AT-SPI accessibility bus。无桌面构建不能证明这些运行能力可用。不要用 root 启动桌面 worker、加入 input 组或自动开启用户无障碍设置。

文件修改使用 openat2、renameat2，不做较弱 syscall 回退；运行时另检查文件系统支持和文件属主。AT-SPI 适配直接使用 zbus，不新增原生 AT-SPI 开发库依赖。即使 AI 桌面范围排除 X11，完整产品的采集构建仍需上方通用依赖。

浏览器扩展采用 Chrome Native Messaging 与分段分片重组（`native-framing.js`），Node 测试不需安装额外依赖（Node 22.16.0，`cd browser-extension && npm test`）。`Browser Agent Contract` CI 运行 Chrome API mock 测试，不进行真实 Native Messaging 连接或页面操作。父工作空间 `pocs/poc-linux-wayland-assistant` 提供显式启用的 GNOME 探针，其 README 记录 Python/GStreamer 运行依赖和外部 timeout。真实 Portal 测试与普通 CI 分开，禁止无筛选运行所有 ignored 测试。

Linux AI 桌面写能力仍需 GNOME 输入抢占和新鲜目标证据才能开放。构建或客户端生成成功不代表桌面验收通过。

AT-SPI 事件订阅绑定 Registry 的唯一 D-Bus owner，服务实例变化会撤销旧订阅，重新注册后才恢复就绪。建立连接及事件注册合计最多等待 6 秒。生命周期监测在周期性身份复核期间继续处理树失效事件；复核最多等待 6 秒，超时或总线断开会撤销 UI 观察就绪状态并使旧节点失效。事件流不能延后复核截止时间。此边界有离线并发测试，但不替代 GNOME 锁屏、应用退出与总线重启的实机验收。

Mutter Notify 回复只证明接口回复，可能早于输入任务处理，也可能对应被丢弃的早期绝对坐标请求。Linux 输出动作仅凭该回复必须保留 OutcomeUnknown，不发布 changed=true，不自动重放；IdleMonitor Core watch 不能补出来源或输入完成屏障。

桌面与 AT-SPI 监测共用 worker 监测归属凭据。替换监测器或重建 worker 后，旧任务的晚到结果和退出清理不能覆盖新监测状态；状态发布与归属更替在同一锁内串行化。

### AI 执行栈预算

AI 编排及审批改动须同时检查原始 future 尺寸、debug/release 编译单帧和 1 MiB / 2 MiB 真实入口组合。运行命令、基线评审和线程检查见 [Agent 栈预算检查](scripts/agent-stack/README.md)。不要扩大线程栈、改变优化等级或增加生产调度边界来规避失败。工程约束不改变 config.toml、数据库或用户功能。
