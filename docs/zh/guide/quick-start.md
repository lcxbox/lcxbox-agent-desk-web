# 快速开始

运行 LCXBOX Agent Desk 有三种方式，按你的网络环境选择。

## 方式一：下载被控端直接运行（推荐） {#desktop-install}

**被控机在局域网内、或本身有公网 IP 时最合适。**被控端自带信令、STUN / TURN 与 Web 控制台，不需要任何额外服务器，浏览器直连即可。

1. 从 [Releases 页面](https://github.com/lcxbox/lcxbox-agent-desk-web/releases)下载对应平台的被控端安装包：

   | 平台 | 安装包 |
   |---|---|
   | Windows x86_64 | `tauri-windows-x86_64.zip` |
   | Linux x86_64 | `tauri-linux-x86_64.zip` |
   | macOS Apple Silicon | `tauri-macos-aarch64.dmg` |
   | macOS Intel | `tauri-macos-x86_64.dmg` |

   这些包都是 Tauri 桌面外壳：它在进程内内嵌被控端服务（以 [`default` 模式](/zh/guide/startup-modes)运行，自带信令、STUN / TURN 与 Web 控制台），并额外提供本地渲染的[防窥屏与白板](/zh/features/privacy-whiteboard)。

2. 运行：

   - **Windows / Linux**：解压后运行 `lcxbox-agent-desk-tauri`。压缩包内还有 `lcxbox-agent-desk-server` 与 `static/`（Web 控制台静态资源），**三者必须保持同级**。
   - **macOS**：打开 `.dmg`，把 **LCXBOX Agent Desk** 拖入「应用程序」后启动。

3. 在桌面客户端打开的控制台中创建管理员账户、同意协议并选择遥测授权。登录后可按首次弹窗提示（或随时从**设置 → 通用 → 设置向导**）进入可重入的自闭环设置向导，无需跳转离页即可逐项完成配置：刷新并授权本机桌面权限、按需连接企业 Manager 或独立开源信令服务器（含公网 TLS 要求开关）、配置默认拒绝/询问（fail-closed）的远程控制权限、审批超时与设备**允许 AI 执行命令**开关（默认关闭，含可折叠高级执行策略）、配置主对话模型与独立审批模型（支持一键复用或自定义配置测试）、直接编辑 TURN 端口范围与监听/外部地址接口，并在最后的**总览与就绪核对**步骤中按需安装操作系统服务。选择询问时需本机有人批准，无法显示审批界面时请求会被拒绝。
4. 在同一局域网的其他机器上打开 `http://<被控机地址>:8081`。登录后可在 [`/system/flags`](/zh/config/config-toml#advanced-settings) 搜索配置，或进入对应的设置页调整。

::: tip 没有公网 IP，但被控机能访问公网？
可以在登录后的**设置向导**上游连接步骤（或之后的**出站连接**设置页）把 Manager 域名填成公共服务器 `lcxbox.app`，并粘贴在其控制台创建的 API 令牌，由它完成信令与 NAT 穿透，控制端随后从 `https://lcxbox.app` 访问该设备。

该公共服务器目前部署在美国，**非美国地区访问可能较慢，甚至无法连通**；对时延敏感或访问不畅时，请改用下面的方式二自建信令服务器。
:::

## 方式二：自建信令服务器

被控机没有公网 IP，又希望链路完全自主可控时使用：向云服务商购买一台有公网 IP 的 VPS，在上面跑信令服务，被控端把信令地址指向它。

1. 在 VPS 上克隆仓库并启动服务。镜像默认以 `signaling` 模式启动，承载 Web 控制台、信令与可选 TURN 中继；桌面采集和输入注入仍由容器外的被控设备完成：

   ```bash
   git clone https://github.com/lcxbox/lcxbox-agent-desk-web.git
   cd lcxbox-agent-desk-web
   printf 'LAD_BOOTSTRAP_TOKEN=%s\n' "$(openssl rand -hex 32)" > .env
   docker compose up -d
   ```

2. 访问 `http://<VPS 地址>:8081`。填写 `.env` 中保存的部署初始化令牌、创建管理员账户、同意协议并选择遥测授权。初始化后仍需保留 `.env`，因为 Compose 每次启动都会校验该必填变量。登录后，纯 `signaling` 模式的**设置向导**会自动隐藏被控端步骤，聚焦 AI 与审批模型及 TURN 中继配置；请在运行被控端的设备上配置上游连接和本机被控权限。

3. 正式投入使用前请先加固：反向代理终结 TLS、TURN 接口与中继端口、各项 `LAD_*` 变量，都在[部署](/zh/guide/deployment)中说明。

4. 在信令服务器控制台的**信令接入令牌**页复制令牌。被控端按方式一下载运行，然后在它的**出站连接**设置页把信令服务器地址填成 `wss://<你的域名>/api/desk/signaling`，令牌填刚才复制的值。之后被控端把这台服务器当作自己的中心，远程桌面、终端和 AI 智能体都经它使用。

::: warning
出于安全考虑，被控端默认拒绝以明文 `ws://` 连接**公网**信令地址（对应 [config.toml 参考](/zh/config/config-toml)中的 `require_secure_signaling`）。回环与内网 / 局域网地址不受此限制，因此纯内网、未配 TLS 的部署可以用 `ws://<VPS 地址>:8081/api/desk/signaling`。
:::

## 方式三：从源码运行（面向开发者）

### 前置条件

- 安装仓库钉定的 [Rust](https://www.rust-lang.org/) 工具链（Edition 2024，Rust 1.100.0）。
- 安装 [Node.js](https://nodejs.org/) 22.16 或更高版本。
- **AV1 编码（可选）**——在 Windows 上需要 [nasm](https://www.nasm.us/)：

  ```bash
  $NASM_VERSION="2.15.05"
  $LINK="https://www.nasm.us/pub/nasm/releasebuilds/$NASM_VERSION/win64"
  curl --ssl-no-revoke -LO "$LINK/nasm-$NASM_VERSION-win64.zip"
  7z e -y "nasm-$NASM_VERSION-win64.zip" -o "C:\nasm"
  set PATH="%PATH%;C:\nasm"
  ```

平台相关的系统依赖（Linux / macOS）见[部署](/zh/guide/deployment)及项目的 `DEVELOPMENT_CN.md`。

### 先启动前端

Debug 构建的桌面外壳会加载 Vite 开发服务器，前端没起来就会白屏：

```bash
cd vite-project
npm ci
npm run dev
```

开发服务器监听 `http://localhost:5174`。

### 再启动被控端外壳

```bash
cargo run -p lcxbox-agent-desk-tauri
```

它内嵌完整服务端，并额外提供防窥屏与白板。如果只需要纯后端而不要 GUI 外壳，改跑 `cargo run -p lcxbox-agent-desk-server`，然后在浏览器访问 `http://localhost:5174`。

## 下一步

- 在[核心概念](/zh/guide/concepts)中了解各部分如何协作。
- 在[启动模式](/zh/guide/startup-modes)中理解不同进程布局。
- 通过 [config.toml 参考](/zh/config/config-toml)调整行为。

## 收藏设备页面与断线恢复

从设备列表进入的页面使用稳定设备地址。设备重启或网络重连后，设备重新上线即可刷新原页面进入；设备身份被重置后会作为新设备，原地址不会指向新身份。地址本身不授予访问权限，每次进入仍校验当前账号及设备授权。

连接变化会关闭旧的桌面、文件和终端通道，并清空待确认操作与上传队列。未完成的传输或命令不会自动重发，请确认实际结果后重新操作。查询状态暂时失败时，可稍后刷新；查询失败不能说明设备离线。

开源信令会区分已登记设备离线和未知设备。重启或断网会保留登记，页面显示设备离线；所有者在设备码管理中删除离线设备的记录后，原收藏链接会指向未知设备。重置身份后，只要旧登记还在，旧地址仍显示离线；新身份使用自己的设备地址。

设备码兑换得到的是固定连接的有限会话；设备重连后需重新兑换仍有效的码，不能把此会话地址当作永久设备入口。

Android 和 iOS 的设备页面同样保留稳定设备身份。设备重新上线后，使用页面的刷新按钮；终端换到新连接时会重新显示 shell 列表，请重新选择。原连接的智能体会话可从恢复入口查阅，设备新连接不会自动接续其中的待处理操作。
