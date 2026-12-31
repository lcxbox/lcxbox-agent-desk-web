# 信令协议

信令通过 WebSocket 承载 SDP / ICE 交换及一组控制消息。共享协议模型位于 `signal-facade/`，信令服务器本身在 `signal/`。

## 消息类型

信令消息建模为 `signal-facade/src/model/signal.rs` 中的 `SignalingType` 枚举。每个变体有**唯一整数值**，并在 `signal/src/service.rs` 的 `handle_message` 中被穷尽处理——刻意**没有 `_ =>` 兜底**，因此编译器会强制确保每种类型都被处理。

## 鉴权

信令端点依调用者不同采用不同鉴权——见[信令鉴权](/zh/security/signaling-auth)。简言之：

- Desk Server 连接信令服务时，使用 WebSocket URL 查询参数中的令牌。
- 浏览器连接信令服务时，使用 Actix-Session Cookie，**不在 URL 中携带令牌参数**。

## 添加新信令类型

1. 在 `SignalingType` 中添加变体（带唯一整数值）。
2. 在 `handle_message` 中处理它——添加转发分支或专用匹配分支。
3. 更新前端：重新生成客户端并在前端 RTC hook 中添加 `onMessage` 处理程序。

跨切面清单见[模块地图](/zh/reference/modules#添加新信令类型)。

## 连接发现

OSS 与 Manager 的 `GET /api/desk/connections` 使用相同的 `RestResponse` 包络：成功时 `success: true`，空列表为 `data: []`；读取失败时 `success: false`，不能显示为设备离线或空设备列表。Manager 共享存储不可用返回 `109`，记录损坏或数据库错误返回 `1`。WebSocket 的 `FetchConnections` 无论成功或失败均返回原请求关联的 `ConnectionsFetched`；客户端先检查 `response_state`，再解析列表。

## 对端报告

信令角色只有 `browser` 和 `server`。节点凭据仅认证 `server`；浏览器权限与显示名称由可信 Cookie 主体裁定。

`ConnectionModel` 分别提供 `version_info`（API 版本、构建号、提交哈希与 debug 标记）、`peer`（角色、操作系统、显示名称）、`exec_capabilities` 与 `ai_agent_settings`。未报告的版本为 `null`，未报告的系统为 `Other`。debug 标记为 false 不证明是 release 构建；能力和设置检查独立于版本号。

节点凭据留在握手 Query 中，不进入连接元数据。私有 Server 登记包含客户端身份、已验证的 shell、PTY 能力、命令时限与智能体设置。shell 只在 URL Query 中使用 CSV，公开能力中使用数组。不再报告源码仓库 URL。

Server 连接的 `device_id` 稳定：OSS 使用持久客户端身份，Manager 使用已登记设备 UUID。该标识不授予访问权限；每次重连的 `connection_id` 会变化。浏览器扩展通过本机 Chrome Native Messaging 直接接入，不再经由 HTTP 查验 `ServerInfo` 进行本地配对。

浏览器桌面、文件与终端连接共用真实客户端构建报告。`ServerInfo.ai_agent.device_settings` 明确表示当前 HTTP 服务是否实现设备级 AI 设置更新，客户端不能根据设备 ID 是否存在来推断该能力。

## 协议主版本、版本请求头与握手门禁

- **当前协议主版本**：`api_version = 1`。
- **客户端版本上报**：HTTP 请求（含 REST、Kubb 与支持流式 SSE）统一携带 `X-Lcxbox-Api-Version`、`X-Lcxbox-Build-Number` 与 `X-Lcxbox-Os` 请求头；主信令、独立终端与 Exec-PTY WebSocket 握手在查询参数中上报 `api_version`、`build_number` 与 `operation_system`。
- **服务端响应头与底线门禁（`126`）**：REST 与信令接口返回 `X-Lcxbox-Server-Api-Version`。低于服务端最低协议主版本或版本号非法的请求返回 `CLIENT_VERSION_UNSUPPORTED`（错误码 `126`），客户端收到后停止自动重连并提示升级。
- **Manager 访问策略（`127`）**：Manager 上的平台管理员拒绝规则命中时返回 `CLIENT_VERSION_REJECTED`（错误码 `127`），并清退匹配的在线会话。

## 独立远端信令链路状态与恢复

在开源或独立被控端上，出站远端信令（`signaling_url`）提供独立的链路状态查询与手动恢复接口（`GET /api/desk/remote-signaling-link/status` 返回 `RemoteSignalingLinkStatus`，`POST /api/desk/remote-signaling-link/retry` 触发重试），与 Manager 链路状态展示和重连彼此隔离。遇到 `126`/`127` 或鉴权暂停时，可独立查看远端信令停连原因并手动恢复。

## 视频编码器能力协商与非视频降级

`RemoteAccessInitializedData.video_encoder_capabilities` 与 `SuggestedSessionSettings.video_encoder` 采用前向兼容线缆项。控制端区分“未上报（旧对端回退）”“已知兼容交集”以及“显式空集/全部未知/交集为空”四种状态：无兼容视频编码器时不发出不兼容的视频 Offer，但保留无视频通道的文件管理 Offer。

## 桌面画面、标注与动作中断（662–668）

智能体使用以下信令核验画面权限、撤销访问、显示只读标注和中断动作。受信中心宿主与被控端通过独立信令处理这些请求。核验回执和撤销通知中的 `revocation_generation` 用于识别已失效的画面许可。

| 信令值 | 变体 | 角色 | 方向与语义 |
| --- | --- | --- | --- |
| `662` | `VerifyDesktopObservation` | 请求 | 中心宿主 → 被控端 daemon：核验当前远控原生会话是否仍允许桌面观察 |
| `663` | `DesktopObservationVerified` | 响应 | 被控端 daemon → 中心宿主：回复允许或闭合拒绝原因（匹配原 `request_id`） |
| `664` | `DesktopObservationStateChanged` | 通知 | 被控端 daemon → 中心宿主：会话关闭、媒体暂停、安全桌面激活、策略撤销、视频源变化或检测到敏感内容（`SensitiveContentDetected`）时主动吊销 |
| `665` | `DisplayCollaborationAnnotation` | 请求 | 中心宿主 → 被控端 daemon：在本人当前远控原生会话上展示或清除只读临时标注 |
| `666` | `CollaborationAnnotationDisplayed` | 响应 | 被控端 daemon → 中心宿主：确认标注展示/清除结果或返回闭合拒绝原因（匹配原 `request_id`） |
| `667` | `InterruptDesktopActions` | 请求 | 中心宿主 → 被控端，按执行范围或连接的版本中断关联动作 |
| `668` | `DesktopActionsInterrupted` | 响应 | 被控端 → 中心宿主，成功和失败均携带原 `request_id` |
