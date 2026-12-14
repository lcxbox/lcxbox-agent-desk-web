import { defineConfig } from 'vitepress'

// GitHub repository the open-source `web` project mirrors to.
const REPO_URL = 'https://github.com/lcxbox/lcxbox-agent-desk-web'

// When publishing to a GitHub Pages *project* site
// (https://<user>.github.io/<repo>/), set DOCS_BASE to '/<repo>/'.
// For a user/org page or a custom domain, keep the default '/'.
const base = process.env.DOCS_BASE ?? '/'

const enNav = [
  { text: 'Guide', link: '/guide/introduction' },
  { text: 'Features', link: '/features/streaming' },
  { text: 'Configuration', link: '/config/config-toml' },
  { text: 'Security', link: '/security/ai-security-model' },
  { text: 'Reference', link: '/reference/architecture' },
]

const enSidebar = [
  {
    text: 'Guide',
    items: [
      { text: 'Introduction', link: '/guide/introduction' },
      { text: 'Quick Start', link: '/guide/quick-start' },
      { text: 'Access Codes', link: '/guide/access-codes' },
      { text: 'Core Concepts', link: '/guide/concepts' },
      { text: 'Startup Modes', link: '/guide/startup-modes' },
      { text: 'Deployment', link: '/guide/deployment' },
    ],
  },
  {
    text: 'Features',
    items: [
      { text: 'Remote Control & Streaming', link: '/features/streaming' },
      { text: 'Remote Access Indicator', link: '/features/host-access-indicator' },
      { text: 'Desktop Language Sync', link: '/features/desktop-language-sync' },
      { text: 'Disconnect & Remote Access Lock', link: '/features/remote-access-lock' },
      {
        text: 'AI Agent and Diagnostics',
        link: '/features/ai-diagnostics',
        collapsed: true,
        items: [
          { text: 'Permissions and approval', link: '/features/agent-approval' },
          { text: 'Files, directories and recovery', link: '/features/agent-files' },
          { text: 'Commands, terminals and sandboxing', link: '/features/agent-commands' },
          { text: 'Desktop and browser', link: '/features/agent-desktop' },
          { text: 'App actions and screenshots', link: '/features/agent-apps' },
          { text: 'Schedules and ongoing work', link: '/features/agent-automation' },
          { text: 'Conversations and messages', link: '/features/agent-chat' },
          { text: 'Credentials and secrets', link: '/features/agent-secrets' },
          { text: 'Attachments and context', link: '/features/agent-context' },
          { text: 'Model settings and usage', link: '/features/agent-models' },
          { text: 'Skills and issues', link: '/features/agent-skills' },
          { text: 'Troubleshooting', link: '/features/agent-troubleshooting' },
        ],
      },
      { text: 'Model Call Metrics', link: '/features/model-metrics' },
      { text: 'Browser Agent Extension', link: '/features/browser-agent-extension' },
      { text: 'Long-term Memory', link: '/features/agent-memory' },
      { text: 'MCP Server', link: '/features/mcp-server' },
      { text: 'Terminal, Files & Clipboard', link: '/features/terminal-files-clipboard' },
      { text: 'Virtual Display', link: '/features/virtual-display' },
      { text: 'Privacy Screen & Whiteboard', link: '/features/privacy-whiteboard' },
      { text: 'Usage Statistics & Retention', link: '/features/usage-statistics' },
    ],
  },
  {
    text: 'Configuration',
    items: [
      { text: 'config.toml Reference', link: '/config/config-toml' },
      { text: 'CLI Arguments', link: '/config/cli' },
    ],
  },
  {
    text: 'Security',
    items: [
      { text: 'AI Security Model', link: '/security/ai-security-model' },
      { text: 'Signaling Authentication', link: '/security/signaling-auth' },
      { text: 'Local Account Security', link: '/security/local-account-security' },
      { text: 'Vulnerability Disclosure', link: '/security/disclosure' },
    ],
  },
  {
    text: 'Reference',
    items: [
      { text: 'Architecture', link: '/reference/architecture' },
      { text: 'Module Map', link: '/reference/modules' },
      { text: 'REST API', link: '/reference/api' },
      { text: 'Signaling Protocol', link: '/reference/signaling-protocol' },
      { text: 'Contributing', link: '/reference/contributing' },
    ],
  },
]

const zhNav = [
  { text: '指南', link: '/zh/guide/introduction' },
  { text: '功能', link: '/zh/features/streaming' },
  { text: '配置', link: '/zh/config/config-toml' },
  { text: '安全', link: '/zh/security/ai-security-model' },
  { text: '参考', link: '/zh/reference/architecture' },
]

const zhSidebar = [
  {
    text: '指南',
    items: [
      { text: '介绍', link: '/zh/guide/introduction' },
      { text: '快速开始', link: '/zh/guide/quick-start' },
      { text: '访问码', link: '/zh/guide/access-codes' },
      { text: '核心概念', link: '/zh/guide/concepts' },
      { text: '启动模式', link: '/zh/guide/startup-modes' },
      { text: '部署', link: '/zh/guide/deployment' },
    ],
  },
  {
    text: '功能',
    items: [
      { text: '远程控制与串流', link: '/zh/features/streaming' },
      { text: '被控端远程访问状态', link: '/zh/features/host-access-indicator' },
      { text: '桌面端语言同步', link: '/zh/features/desktop-language-sync' },
      { text: '主动断开与远程访问锁定', link: '/zh/features/remote-access-lock' },
      {
        text: 'AI 智能体与设备诊断',
        link: '/zh/features/ai-diagnostics',
        collapsed: true,
        items: [
          { text: '权限与审批', link: '/zh/features/agent-approval' },
          { text: '文件、目录与恢复', link: '/zh/features/agent-files' },
          { text: '命令、终端与沙箱', link: '/zh/features/agent-commands' },
          { text: '桌面与浏览器', link: '/zh/features/agent-desktop' },
          { text: '应用操作与截图', link: '/zh/features/agent-apps' },
          { text: '定时任务与持续工作', link: '/zh/features/agent-automation' },
          { text: '对话与消息', link: '/zh/features/agent-chat' },
          { text: '凭据与密钥', link: '/zh/features/agent-secrets' },
          { text: '附件与上下文', link: '/zh/features/agent-context' },
          { text: '模型设置与用量', link: '/zh/features/agent-models' },
          { text: '技能与工单', link: '/zh/features/agent-skills' },
          { text: '故障排查', link: '/zh/features/agent-troubleshooting' },
        ],
      },
      { text: '模型调用指标', link: '/zh/features/model-metrics' },
      { text: '浏览器智能体扩展', link: '/zh/features/browser-agent-extension' },
      { text: '长期记忆', link: '/zh/features/agent-memory' },
      { text: 'MCP 服务', link: '/zh/features/mcp-server' },
      { text: '终端 / 文件 / 剪贴板', link: '/zh/features/terminal-files-clipboard' },
      { text: '虚拟显示器', link: '/zh/features/virtual-display' },
      { text: '防窥屏与白板', link: '/zh/features/privacy-whiteboard' },
      { text: '用量统计与数据保留', link: '/zh/features/usage-statistics' },
    ],
  },
  {
    text: '配置',
    items: [
      { text: 'config.toml 参考', link: '/zh/config/config-toml' },
      { text: 'CLI 参数', link: '/zh/config/cli' },
    ],
  },
  {
    text: '安全',
    items: [
      { text: 'AI 安全模型', link: '/zh/security/ai-security-model' },
      { text: '信令鉴权', link: '/zh/security/signaling-auth' },
      { text: '本地账户安全', link: '/zh/security/local-account-security' },
      { text: '漏洞披露', link: '/zh/security/disclosure' },
    ],
  },
  {
    text: '参考',
    items: [
      { text: '架构总览', link: '/zh/reference/architecture' },
      { text: '模块地图', link: '/zh/reference/modules' },
      { text: 'REST API', link: '/zh/reference/api' },
      { text: '信令协议', link: '/zh/reference/signaling-protocol' },
      { text: '贡献指南', link: '/zh/reference/contributing' },
    ],
  },
]

export default defineConfig({
    base,
    title: 'LCXBOX Agent Desk',
    description:
      'An AI-native, open-source high-performance WebRTC remote desktop.',
    lastUpdated: true,
    cleanUrls: true,
    metaChunk: true,

    // Keep the repo's own README out of the published site.
    srcExclude: ['README.md'],

    head: [['link', { rel: 'icon', href: `${base}favicon.svg` }]],

    themeConfig: {
      socialLinks: [{ icon: 'github', link: REPO_URL }],
      search: { provider: 'local' },
    },

    locales: {
      root: {
        label: 'English',
        lang: 'en-US',
        themeConfig: {
          nav: enNav,
          sidebar: enSidebar,
          editLink: {
            pattern: `${REPO_URL}/edit/main/docs/:path`,
            text: 'Edit this page on GitHub',
          },
        },
      },
      zh: {
        label: '简体中文',
        lang: 'zh-CN',
        link: '/zh/',
        themeConfig: {
          nav: zhNav,
          sidebar: zhSidebar,
          outline: { label: '本页目录' },
          docFooter: { prev: '上一页', next: '下一页' },
          lastUpdatedText: '最后更新',
          returnToTopLabel: '返回顶部',
          sidebarMenuLabel: '菜单',
          darkModeSwitchLabel: '外观',
          editLink: {
            pattern: `${REPO_URL}/edit/main/docs/:path`,
            text: '在 GitHub 上编辑此页',
          },
        },
      },
    },
})
