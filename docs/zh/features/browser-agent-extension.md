# 浏览器智能体扩展

LCXBOX Chrome 扩展是 AI 智能体唯一支持的浏览器适配器。它运行在被控端 Chrome 中，通过 Chrome Native Messaging（`com.lcxbox.agent_desk`）自动连接到同用户被控端持有的本地 IPC 通道。旧的 WebSocket 本地桥、配对码流程、DevTools MCP 适配器、相关开关与启动链路均已移除。

## 安装与连接

1. 确认被控端 LCXBOX 正在运行。桌面启动时会自动为用户级 Chrome/Chromium/Brave/Edge 注册原生消息宿主清单 `com.lcxbox.agent_desk`，并将随包附带的扩展同步到固定的本机用户目录：
   - Windows：`%LOCALAPPDATA%\LCXBOX\AgentDesk\browser-extension`
   - macOS：`~/Library/Application Support/LCXBOX/AgentDesk/browser-extension`
   - Linux：`~/.local/share/lcxbox-agent-desk/browser-extension`
   可在被控端执行 `lcxbox-agent-desk-server browser-host extension-path` 查看或触发同步（加 `--print-only` 仅输出预期路径），或从发布页下载独立的 `lcxbox-browser-extension.zip`。如需手工管理原生宿主注册，仍可执行 `lcxbox-agent-desk-server browser-host register|status|uninstall`。
2. 在被控端 Chrome 打开 `chrome://extensions`，启用“开发者模式”，选择“加载已解压的扩展程序”，然后选择上方对应的本机 `browser-extension` 目录。扩展的 `manifest.json` 固定了 RSA 公钥（`"key"`），从而保证 Chrome 派生的扩展 ID 与原生宿主清单的 `allowed_origins` 精确一致。
3. 打开扩展弹窗，确认状态为“已连接 LCXBOX”；若被控端晚于浏览器启动，可点击弹窗中的“重新连接”。
4. 在 Chrome 中打开目标 HTTP/HTTPS 站点，并在扩展弹窗中点击“允许当前站点”（或“允许所有 HTTP/HTTPS 网站”）；仅本机回环源（`http://127.0.0.1/*`、`http://localhost/*`）默认内置，其余站点授权由 Chrome 提示并管理。

## 安全边界

扩展只接受 AI 智能体公开的版本化 typed action：打开或导航页面、获取有界 accessibility 快照、等待 opaque element、填写审核过的字段（支持可选 `commit_enter`）、上传经核验的文件（最大 16 MiB，支持会话新建工件或已授权目录文件），以及在对应 grant 下激活 opaque element。它不开放任意 JavaScript、原始 DOM、Cookie、Storage、历史记录、网络日志、下载管理或本机文件路径。

Native Messaging 依托操作系统同用户隔离边界保护：Chrome 仅启动本机宿主 `lcxbox-agent-desk-server`，后者通过用户级私密 IPC 与运行中的桌面会话对接——Unix 侧为 `0700`/`0600` Unix Socket（校验 `SO_PEERCRED` / `getpeereid`，Linux 上进一步绑定活跃 GNOME Wayland 会话），Windows 侧为限制到 `SY`/`BA`/当前用户 SID 且带 Medium Integrity Level SACL 的 Named Pipe。Host → Extension 方向超过 768 KiB 的响应按原始 UTF-8 字节以 512 KiB 切片并通过 `chunk` envelope 做 Base64 传输，确保每帧严格低于 Chrome 1 MiB 硬上限，并在扩展侧严格按序重组与校验上限。

密码不会进入投影。附件在跨越 edge bridge 前会核对大小与 SHA-256，扩展内部还会再次核对。页面和元素引用绑定 Chrome profile、标签页、文档 incarnation、origin 与 revision；页面导航或扩展重连后，旧引用会 fail closed。

填写、上传或激活引用控件前，扩展会复核控件角色及可访问名称是否仍与观察结果一致。任一变化都会使旧引用被拒绝；需要重新观察页面后再请求新操作。

被控端本地 `computer_use.browser_semantic` 默认开启；浏览器操作还需要同时开启 Computer Use 总开关并保持 Chrome 扩展处于已连接状态，扩展断开时不能执行浏览器操作。登录目标网站或启用内置平台 Skill（`gmail-web`、`slack-web`）均不会跳过逐项授权；每次浏览器写操作均通过确认摘要展示目标 origin、操作类型、可选目标网址、目标元素角色与名称（不暴露表单填写值），以及上传文件名与大小。

打开或导航页面后，扩展同时检查当前加载状态和完成事件。初始化期间错过完成事件时，无需因此等待整个导航超时；状态查询无响应也不会延长原有超时。

页面动作丢失响应时，扩展不会重发该动作；请先检查页面，再请求新操作。重新连接会刷新表面引用并阻止等待中的旧命令再发起新的浏览器写操作；已经提交给 Chrome 的操作仍可能完成。

桥命令的总时限为 32 秒。到期后断开原生通道，并禁止延迟恢复的旧任务继续提交动作；这不会取消已经交给浏览器的操作，其结果仍可能未知。
