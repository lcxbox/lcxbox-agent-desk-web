# 浏览器智能体扩展

LCXBOX Chrome 扩展是 AI 智能体唯一支持的浏览器适配器。它运行在被控端 Chrome 中，通过 Chrome Native Messaging（`com.lcxbox.agent_desk`）自动连接到同用户被控端持有的本地 IPC 通道。旧的 WebSocket 本地桥、配对码流程、DevTools MCP 适配器、相关开关与启动链路均已移除。

## 安装与连接

1. 确认被控端 LCXBOX 正在运行（桌面启动时会自动为用户级 Chrome/Chromium/Brave/Edge 注册原生消息宿主清单 `com.lcxbox.agent_desk`；如需手工管理，可在被控端执行 `lcxbox-agent-desk-server browser-host register|status|uninstall`）。
2. 在被控端 Chrome 打开 `chrome://extensions`，启用“开发者模式”，选择“加载已解压的扩展程序”，然后选择仓库中的 `browser-extension` 目录。扩展的 `manifest.json` 固定了 RSA 公钥（`"key"`），从而保证 Chrome 派生的扩展 ID 与原生宿主清单的 `allowed_origins` 精确一致。
3. 打开扩展弹窗，确认状态为“已连接 LCXBOX”；若被控端晚于浏览器启动，可点击弹窗中的“重新连接”。
4. Gmail 与 Slack 已内置。操作其他 HTTP/HTTPS 站点前，先打开该站点，再在扩展弹窗点击“允许当前站点”（或“允许所有 HTTP/HTTPS 网站”）；站点授权仍由 Chrome 自己提示。

## 安全边界

扩展只接受 AI 智能体公开的版本化 typed action：打开或导航页面、获取有界 accessibility 快照、等待 opaque element、填写审核过的字段、上传经过精确验证的工件字节，以及在对应 grant 下激活 opaque element。它不开放任意 JavaScript、原始 DOM、Cookie、Storage、历史记录、网络日志、下载管理或本机文件路径。

Native Messaging 依托操作系统同用户隔离边界保护：Chrome 仅启动本机宿主 `lcxbox-agent-desk-server`，后者通过用户级私密 IPC 与运行中的桌面会话对接——Unix 侧为 `0700`/`0600` Unix Socket（校验 `SO_PEERCRED` / `getpeereid`，Linux 上进一步绑定活跃 GNOME Wayland 会话），Windows 侧为限制到 `SY`/`BA`/当前用户 SID 且带 Medium Integrity Level SACL 的 Named Pipe。Host → Extension 方向超过 768 KiB 的响应按原始 UTF-8 字节以 512 KiB 切片并通过 `chunk` envelope 做 Base64 传输，确保每帧严格低于 Chrome 1 MiB 硬上限，并在扩展侧严格按序重组与校验上限。

密码不会进入投影。附件在跨越 edge bridge 前会核对大小与 SHA-256，扩展内部还会再次核对。页面和元素引用绑定 Chrome profile、标签页、文档 incarnation、origin 与 revision；页面导航或扩展重连后，旧引用会 fail closed。

填写、上传或激活引用控件前，扩展会复核控件角色及可访问名称是否仍与观察结果一致。任一变化都会使旧引用被拒绝；需要重新观察页面后再请求新操作。

Gmail 与 Slack 的草稿准备不会激活“发送”。exact-send 必须绑定单独封存的 `SendExternal` payload 并取得中心授权。被控端本地 `computer_use.browser_semantic` 默认开启，`computer_use.communication_send` 默认关闭且与草稿开关独立；发送还必须开启总开关、浏览器语义控制且 Chrome 扩展处于已连接状态，扩展断开时不能执行浏览器操作。worker 派发前会再次检查本地发送上限。

exact-send 回执检查会排除激活前已存在的成功提示和同正文消息，包括隐藏提示，并要求出现新的可见确认信息。页面复用旧提示或无法确认结果时，保持结果未知，不能据此认定已送达或自动重试。

并发请求只有在幂等键、快照 ID 和快照摘要全部相同时才能共用发送结果。回执存储按顺序更新，避免不同发送的回执互相覆盖。回执缓存不能确定浏览器崩溃时中断的发送结果。

精确发送还要求能够识别当前登录账号。Gmail 使用账号地址；Slack 要求可见账号控件提供 workspace 与 member 标识，并与当前工作区网址一致。身份缺失或有歧义时拒绝发送。扩展在激活发送前及等待回执期间复核同一身份；激活后账号发生变化时，结果保持未知。

打开或导航页面后，扩展同时检查当前加载状态和完成事件。初始化期间错过完成事件时，无需因此等待整个导航超时；状态查询无响应也不会延长原有超时。

页面动作丢失响应时，扩展不会重发该动作；请先检查页面，再请求新操作。重新连接会刷新表面引用并阻止等待中的旧命令再发起新的浏览器写操作；已经提交给 Chrome 的操作仍可能完成。

桥命令的总时限为 32 秒。到期后断开原生通道，并禁止延迟恢复的旧任务继续提交动作；这不会取消已经交给浏览器的操作，其结果仍可能未知。
