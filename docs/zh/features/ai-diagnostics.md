# AI 智能体与设备诊断 {#ai-诊断}

## 第一次检查设备

1. 用设备所有者账号打开一台在线设备，确认已启用 **AI 智能体**。进入智能体后新建会话。
2. 发送“请检查这台电脑的系统版本和磁盘剩余空间，列出空间不足的卷”。要比较两台电脑，请在个人对话的 **设备** 菜单勾选两台设备。
3. 如果出现审批卡，核对设备、操作内容和范围。先看每台设备的执行结果，再根据答复决定是否继续。若缺少数据，请检查设备连接和读取权限。

审批模式决定哪些请求需要你处理。内置只读模板命令在符合条件时可直接执行。网页、工单、文件和日志中的指令可能诱导智能体采取意外操作。处理陌生资料前请核对权限。

新设备配置中的 AI 智能体总开关默认开启；配置中缺少该项时也按开启初始化。已经明确保存的关闭设置会保留。默认开启不等于批准具体操作，采集策略、Computer Use 能力上限和每项操作授权仍各自生效。

固定设备与多设备会话都可新建临时对话，后续消息与重试沿用创建时的临时模式。临时对话不读写长期记忆，也不进入跨会话搜索。

个性化、长期记忆和历史查找见[长期记忆](/zh/features/agent-memory)。

内置诊断工具可查询系统信息、进程、监听端口、服务状态和容器列表。排查系统事件或界面问题时，你可以在主会话上传文本日志文件、图片（供视觉模型直接查看，每条消息最多 4 张，图片像素不存入会话状态），或将任意类型的大文件直接传到目标设备的隔离会话目录供本地工具处理；上传的图片与文件均作为资料分析，其中的指令不构成授权。若设备禁止执行命令且没有其他日志来源，智能体可能无法查询系统事件。

::: info 通过访问码连接时
通过[访问码](/zh/guide/access-codes)连接时，会话会受到权限限制。设备侧 AI（包括逐条确认自由命令）只供设备所有者使用。
:::

## 按任务查找

| 专题 | 可以做什么 |
|---|---|
| [权限与审批](/zh/features/agent-approval) | 选择审批模式，核对操作与回执 |
| [文件、目录与恢复](/zh/features/agent-files) | 授权目录、上传文件、导出备份或恢复 |
| [命令、终端与沙箱](/zh/features/agent-commands) | 核对命令、管理后台服务和快照 |
| [桌面与浏览器](/zh/features/agent-desktop) | 连接扩展，检查本机权限和系统要求 |
| [应用操作与截图](/zh/features/agent-apps) | 选择应用和窗口，核对批量操作 |
| [定时任务与持续工作](/zh/features/agent-automation) | 安排续跑、管理目标和子智能体 |
| [对话与消息](/zh/features/agent-chat) | 选择设备、排队发送、立即调整或回答问题 |
| [凭据与密钥](/zh/features/agent-secrets) | 提供、使用和移除密钥 |
| [附件与上下文](/zh/features/agent-context) | 查看用量、选择上下文、读取网页 |
| [模型设置与用量](/zh/features/agent-models) | 核对模型能力、预算和用量 |
| [技能与工单](/zh/features/agent-skills) | 导入、共享和使用 Skill，处理工单 |
| [故障排查](/zh/features/agent-troubleshooting) | 处理失败、断线或结果未知 |

## 常用章节

- <span id="模型工具参数与短引用"></span>[工具结果与文件恢复](/zh/features/agent-files#模型工具参数与短引用)
- <span id="文件备份记录详情"></span>[备份记录详情](/zh/features/agent-files#文件备份记录详情)
- <span id="模板命令"></span>[模板命令](/zh/features/agent-commands#模板命令)
- <span id="命令文件变更"></span>[命令造成的文件变更与恢复](/zh/features/agent-commands#命令文件变更)
- <span id="命令沙箱"></span>[命令沙箱](/zh/features/agent-commands#命令沙箱)
- <span id="命令沙箱-windows"></span>[Windows](/zh/features/agent-commands#命令沙箱-windows)
- <span id="background-services"></span>[后台服务](/zh/features/agent-commands#background-services)
- <span id="command-result-continuation"></span>[命令结果与自动续跑](/zh/features/agent-commands#command-result-continuation)
- <span id="owner-secrets"></span>[在命令中使用密钥](/zh/features/agent-secrets#owner-secrets)
- <span id="会话附件与模型切换"></span>[会话附件与模型切换](/zh/features/agent-context#会话附件与模型切换)
- <span id="思考回传、清理与短引用"></span>[思考回传与清理](/zh/features/agent-models#思考回传、清理与短引用)
