# 部署

## Docker（信令服务器推荐方式）

```bash
printf 'LAD_BOOTSTRAP_TOKEN=%s\n' "$(openssl rand -hex 32)" > .env
docker compose up -d
```

访问 `http://localhost:8081`，填写 `.env` 中的令牌并设置管理员账户。初始化后仍需保留
`.env`，Compose 每次启动都会校验该必填变量。如需自定义镜像，使用 `./build_docker.sh`。

### 需要持久化的状态

服务端写入的是 [config.toml 参考](/zh/config/config-toml)中说明的平台标准路径，而不是运行
目录。容器内以 root 运行，因而落在 Linux 系统级路径上，所以 Compose 文件把三个必须比容器
活得更久的目录做了 bind mount：

| 宿主机路径 | 容器内路径 | 内容 |
|---|---|---|
| `./conf` | `/etc/lcxbox-agent-desk` | `config.toml` |
| `./data` | `/var/lib/lcxbox-agent-desk` | 信令与执行台账数据库、远程访问状态 |
| `./logs` | `/var/log/lcxbox-agent-desk` | 滚动日志 |

丢失 `./data` 会一并丢掉信令侧状态、访问码、AI 服务商配置与审计记录，请与 `./conf` 一起备份。

[模型调用指标](/zh/features/model-metrics)使用 signal 数据目录内独立的
`model-metrics.sqlite`。从当前空观测 schema 开始采集，不导入旧 Token 桶或日志。
使用一致的 SQLite 备份，或停服务后复制文件；只复制运行中的数据库主文件可能遗漏已提交的
WAL 数据。指标存储故障不影响模型调用及业务信令、执行账本。恢复组件访问或当前格式备份即可，
不要通过删除业务库或重置会话处理统计故障。

### TURN 中继端口

中继端口范围（`[turn]` 的 `relay_min_port` / `relay_max_port`，默认 `50000-50050`）**默认
不映射**。若要由这台服务器承担中继，请在 `docker-compose.yml` 中取消该端口范围的注释、在安全组
放行，并把 `[[turn.interfaces]]` 的 `external` 设为本机公网地址——见下方[网络与 NAT 穿透](#网络与-nat-穿透)。

## 从源码构建生产版本

```bash
# 后端
cargo build --release

# 前端
cd vite-project
npm run build
```

## 系统依赖

### Linux

```bash
sudo apt install -y build-essential pkg-config libssl-dev libasound2-dev \
  libpipewire-0.3-dev libx11-dev libxcb1-dev libxcb-randr0-dev libxext-dev \
  clang libclang-dev cmake libvpx-dev
```

### macOS

通过 Homebrew 安装（`x264` 与 `libvpx` 经 `pkg-config` 解析；`cmake` 用于从源码构建内置 Opus）：

```bash
brew install pkgconf libvpx x264 cmake
```

在 Apple Silicon 上，确保 `pkg-config` 能找到 Homebrew 的 `.pc` 文件：

```bash
export PKG_CONFIG_PATH="/opt/homebrew/lib/pkgconfig:$PKG_CONFIG_PATH"
```

如需无人值守访问，请在 Web 控制台打开**系统设置 → macOS 状态 → 自动登录**。
卡片会显示 FileVault、已配置的自动登录用户与当前用户，并提供可复制的启用/禁用命令。
启用命令使用 `sysadminctl ... -password -`：请在终端中执行，由 macOS 交互式请求密码；
网页绝不读取或处理密码。FileVault 与自动登录互斥，因此 FileVault 开启时页面会禁用
启用操作。

### Windows

无需额外依赖；一切由 Cargo 自动管理。（AV1 编码可选地需要 [nasm](https://www.nasm.us/)——见[快速开始](/zh/guide/quick-start)。）

## 网络与 NAT 穿透

server 内置信令、STUN 与 TURN。跨 NAT 连接时：

- 连接优先**直连 WebRTC P2P**，仅当穿透失败时才回退到 **TURN 中继**。
- 对外访问时，确保**信令**端点可达，且配置的**中继端口范围**已开放/映射。
- TURN realm、凭据、接口与中继端口范围在 `[turn]` 下配置——见 [config.toml 参考](/zh/config/config-toml)。

## 扩展进程布局

对于多会话主机或采集安全界面，运行 [service-daemon 模式](/zh/guide/startup-modes)，或用 `--startup-mode signaling` 把信令服务单独拆出。

## 本地 Computer Use 应用策略

Computer Use 总开关及桌面与应用能力在被控端 **设置 → 本地 AI 策略 → Computer Use** 中设置，owner、同源与 revision 检查与下文相同。配置文件中对应 `[computer_use]` 段：新配置的 `enabled`、`observe`、`office_semantic`、`iwork_semantic`、`generic_semantic_ui`、`raw_input_fallback` 与 `browser_semantic` 默认为 `true`（缺少该键也按 `true` 读取），本地消息草稿开关 `communication_handoff` 默认为 `false`，已有文件中写明的值（如 `enabled = false`）保持不变。文件操作和撤销命令造成的文件修改不受这一段影响。

被控端的 **设置 → 本地 AI 策略 → 应用限制 → 高级** 提供可选的完整可执行路径限制。读取和保存要求设备自己网页控制台上的 owner 登录态，且请求同源（`Origin` 与 `Host` 一致，含端口）；控制台可在本机或其他电脑上打开。Manager 和访问码会话不能修改，也没有信令通道代理此策略。

`computer_use.allowed_application_paths = []` 表示**不额外限制应用**，不再表示拒绝所有应用；已有非空列表继续生效。macOS 应填写可执行文件路径（例如 `/System/Applications/Calculator.app/Contents/MacOS/Calculator`），不是 `.app` 目录。该策略作用于通用 UI 观察、语义 UI 操作及裸输入回退，不授予模型外发或动作权限，不替代 TCC、精确目标绑定和智能体总开关。

保存检查当前 revision，经设置协调器持久化，并等待全部存活 worker（含便携模式）精确确认。确认失败会返回错误并停止旧 worker，请重启被控端后重新读取策略；磁盘失败则保留原有生效值。不要在运行中直接改配置文件绕过版本检查。

同机验证可选择 **5 秒后观察**，然后切换目标应用。请求观察的是执行时的被控端前台应用，不提供后台应用读取；取消、切换设备、关闭智能体和离开页面都会撤销倒计时且不采集内容。

## 公网部署加固

把 server 暴露到公网时（通常置于终结 TLS 的反向代理之后），注意：

- **`LAD_COOKIE_SECURE`**——控制会话 Cookie 的 `Secure` 属性。默认 `false`，以便本地 / 局域网 HTTP 访问保留会话。HTTPS 部署应设 `LAD_COOKIE_SECURE=true`，使 Cookie 仅经 HTTPS 发送。
- **`LAD_BOOTSTRAP_TOKEN`**——在 Compose 示例以外是可选项；配置后，`/api/init` 必须携带该值。连接探测接口（`POST /api/connection/verify`）已收紧至登录后管理员鉴权作用域，初始化前不再开放。变量存在但为空会导致启动失败。请使用至少 32 个随机字节，不要放入 URL 或日志。Compose 示例通过 `${...:?}` 强制要求它。
- **`LAD_TRUSTED_PROXIES`**——逗号分隔的代理 IP/CIDR。默认信任回环地址（`127.0.0.0/8`、`::1`），其他代理或容器网段必须显式配置。只有可信 peer 才能提供 `X-Forwarded-For`。除非服务器只能经会覆盖 XFF 的代理访问，否则不要使用 `*`。
- **`LAD_AUTH_IPV6_PREFIX_LEN`**——IPv6 限流前缀，默认 `64`，合法范围 `1..=128`；IPv4 固定为 `/32`。
- **`LAD_AUTH_RATE_LIMIT_MAX_BUCKETS`**——登录和 redeem 的有界容量档位，默认 `65536`，普通部署无需调整。
- **`LAD_PROVIDER_SSRF_MODE`**——防护中心大脑代用户拨号其配置的模型供应商 `base_url` 时的 SSRF（指向内网服务或云元数据端点）。**只管私网可达性**（与下方 TLS 开关正交）；云元数据段在任何模式下都被拦截。取值：
  - `relaxed`（默认）——允许私网 / 回环目标（本地模型网关，如 `http://localhost:11434`）。
  - `strict`——拒绝私网 / 回环 / CGNAT / ULA 目标；连接期再校验解析到的 IP（防 DNS 重绑定）。当不可信用户可配置供应商时使用。
- **`LAD_ENFORCE_PUBLIC_TLS`**——是否允许以**明文**（`http`）拨号**公网**目标。默认 `true`（仅显式设为 `false` / `0` / `no` / `off` 才关闭）。开启时，对公网地址的明文拨号会在连接前被拒（api_key 绝不明文外泄）；私网 / 回环 / 局域网目标始终豁免，云元数据段无论如何始终拦截。与 SSRF 模式正交：要放行公网明文供应商，关闭本开关即可，**无需**切到 `relaxed`（那会额外放开私网目标）。
- **`LAD_MODEL_MAX_INFLIGHT`**——单实例中心大脑的真实模型调用并发上限，默认 `2`，合法范围 `1..=64`。主智能体、子智能体、上下文压缩与审批模型共用先进先出队列；等待队列最多为并发数的 `8` 倍，最长等待 `60` 秒。等待子任务、权限决定或后台命令不占模型槽位；排队结束仍须重新核对原来源、租约和模型配置。变量在进程内首次调用时读取，修改后重启；非法值拒绝新调用。已进入持久化发送边界但没有真实用量回执的调用继续保留未知用量，未进入该边界的预留可释放。
- **Web Search**——在中央服务器的**系统设置 → 网页搜索**（`/system/web-search`）配置，内嵌及独立信令模式均支持。首次初始化默认 DuckDuckGo，无需 API Key；也可选择 Brave 或 Tavily 并填写对应密钥。配置保存在当前 `config.toml` 的 `[web_search]`，不接受 `LAD_*` 覆盖。密钥只写不回显，切换厂商清除前一家密钥；选择 API 厂商后缺少密钥时不可用，不会自动回退。
- **测试与授权**——加载和保存配置不触发搜索。**测试连接**仅发送固定公开词“Rust programming language”，可能消耗厂商配额，不保存当前编辑、不使用会话内容；它是独立于AI智能体任务的管理连接测试。智能体可以结合前文拟定公开搜索词。实际搜索受智能体总开关控制，发送给厂商的查询参数须与外发授权一致。切换厂商或更新配置后，旧搜索授权不能用于后续派发；配置冲突或保存结果不确定时请重新加载。DuckDuckGo 免 API 配置不代表无限请求，限流、验证码及异常页面正常报错，不伪装为空结果；模型费用另计。
- **没有运行时 API 文档端点**：server 不提供 Swagger UI / ReDoc / RapiDoc / Scalar，也不提供 `/openapi.json`，公网上因此没有这一类可被探测的面。需要规范时用离线 `dump-openapi` 生成（见 [REST API 参考](/zh/reference/api)）。
- 把 server 置于反向代理之后，由其终结 TLS、透传 `Host`，并为信令转发 WebSocket `Upgrade` 头。
- 同机原生反向代理通常从 loopback 连接，可直接使用默认信任；代理容器通常从 bridge/container 地址连接，必须显式加入其实际 peer CIDR。若 Docker 或四层代理已经丢失真实源地址且不提供 XFF，应用无法恢复，所有客户端只能共享一个限流 bucket。
- server 当前没有 CORS 中间件，浏览器无法通过跨源预检向 loopback peer 发送自定义 XFF。未来增加 CORS、Private Network Access 放行或 XFF 请求头放行时，必须重新评审默认 loopback 信任边界。

## 在无桌面服务器上重置登录密码

通过 SSH 登录运行服务的机器，以服务账号或本机管理员身份，在交互式终端执行：

```sh
lcxbox-agent-desk-server reset-password
```

如果启动服务时指定了配置文件，给命令加上同一份 `--config-file-path /path/to/config.toml`。使用仓库的 Compose 部署时，在项目目录执行：

```sh
docker compose exec remote-desk /app/lcxbox-agent-desk-server reset-password
```

核对终端显示的配置路径，按提示输入两次新密码。输入时字符隐藏。服务需要正在运行，新密码立即生效，原浏览器会话需要重新登录。容器默认采用桥接网络，端口映射来的请求可能被识别为非本机；在容器内执行上述命令即可。
