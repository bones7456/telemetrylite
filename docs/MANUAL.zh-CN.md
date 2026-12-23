# 使用手册

[English](MANUAL.md) | 简体中文

TelemetryLite 是部署在你自己服务器上的 App 数据后端:使用统计上替代 **TelemetryDeck**,反馈、评分和问卷上替代 **Airtable**。你基本不用自己写代码:**接入交给 AI 编程 agent,数据问题交给 AI agent 回答。** 你只需要从管理界面复制两段提示词。

## 1. 安装并登录(只做一次)

```sh
curl -fsSL https://github.com/bones7456/telemetrylite/releases/latest/download/install.sh -o install.sh
sh install.sh --domain telemetry.example.com --email you@example.com
```

脚本会打印管理员密码,**只显示一次**,请保存好。打开 `https://telemetry.example.com/`,登录,创建一个 App。(更多选项、升级、备份见 [DEPLOY.zh-CN.md](DEPLOY.zh-CN.md)。)

## 2. 让 agent 接入你的 App

1. 在管理界面打开 App →「设置」→「签发新 key」(写入 key,只显示一次)。
2. 往下找到「让 AI agent 完成接入」:提示词里已经填好了服务器地址、App ID 和刚签发的 key。点「复制提示词」。
3. **在 App 仓库的根目录**打开 Claude Code、Codex、Cursor 或其他编程 agent,粘贴进去。

agent 会识别平台、添加 SDK、指向你的服务器、构建项目并发送一条测试事件。到 App →「事件」页确认收到了(🧪 表示 debug 构建发来的测试数据)。

需要知道的:

- **所有平台用同一个 App。** 把同一段提示词分别粘贴到 iOS 和 Android 的仓库里即可,管理界面会自己区分平台。
- 想自己动手:[AGENT_PROMPT.zh-CN.md](AGENT_PROMPT.zh-CN.md) 里是同一段提示词,带占位符。

## 3. 收集反馈、评分和问卷(替代 Airtable)

1. **发送。** 粘贴第 2 步的提示词时补一句,比如「再加一个反馈表单,有 1–5 星评分和一段文字」或「把我们发到 Airtable 的反馈改发到这个服务器」。agent 会用同一个写入 key、按 Airtable 的格式发送记录;表和字段由第一条记录自动创建。如果 App 已经在用 Airtable,它只会改地址和令牌;再运行一次[导入脚本](RECORDS.zh-CN.md#复制已有数据scriptsimport_airtablepy),把旧记录也搬过来。
2. **处理。** App →「表格」:在「字段」页设置类型(评分、单选的选项),加一个「仅管理员」字段(比如 *Status*)用来跟进处理,字段确定后锁定表结构。在「记录」页按字段筛选、填写处理状态,点击用户可以看到他在 App 里做了什么。「汇总」页显示均值、趋势、NPS 和占比;「导出 CSV」可以把全部数据拿到表格软件里。
3. **提问。** 用第 4 步的 agent 问,比如「总结这周的反馈,按主题分组」。

哪些 Airtable 的用法能带过来、哪些不能:见 [RECORDS.zh-CN.md](RECORDS.zh-CN.md#与-airtable-对比)。

## 4. 让 agent 回答你的问题

1. App →「设置」→「签发读取 key」(只读,只显示一次)。
2. 在「让 AI agent 分析数据」的框里写下你的问题,点「复制提示词」。
3. 粘贴给任何能执行 `curl` 的 agent(Claude Code、Codex 等)。

agent 会先读 `/r/v1/`,那里说明了你有哪些数据、怎么查询,然后执行查询,用数字回答你。适合这样问:

- *最近 30 天每天有多少人在用?都在用哪些版本?*
- *10 月安装的用户现在还有多少在用?和 9 月比呢?*
- *这周哪些错误变多了?集中在哪些机型上?*
- *总结一下这个月的一星反馈。这些用户写反馈之前在 App 里做了什么?*
- *各个 App 版本的平均评分是多少?NPS 在上升吗?*

在同一个会话里继续追问即可,agent 会记住 key 和上下文。读取 key 只能读这一个 App;用完可以在「设置」里吊销。(接口细节见 [READ_API.zh-CN.md](READ_API.zh-CN.md)。)

## 5. 自己看

管理界面上能直接看到同样的数据:「概览」(用户、事件、留存、版本、各维度分布)、「用户」、「事件」(原始事件)、「事件类型」、「错误」、「表格」(反馈和问卷记录,带汇总、筛选和 CSV 导出,见 [RECORDS.zh-CN.md](RECORDS.zh-CN.md))和「设置」。每个页面都能选时间范围、正式数据或测试数据;App 有多个平台时还能按平台筛选。

想在「事件」页区分不同用户(比如免费和付费),在「设置」里配「标记参数」:App 每条事件都带的一个自定义参数名(如 `tier`)、常见值(如 `free`),以及可选的字母对照(如 `purchased=P, grandfathered=G`)。之后每条事件会把这个值写成用户色块里的一个字母(常见值或没带这个参数的不写),页面上方有图例和按值筛选。

## 小提示

- **key 只显示一次。** 丢了就签发一个新的,再把旧的吊销。写入 key 会打包进 App,应当视为公开:它只能发送数据。读取 key 要保密。
- **测试数据单独存放。** debug 构建发来的事件和记录都是测试数据,切换到「测试数据」才能看到。
- **隐私。** 从不存储 IP 地址,用户是匿名哈希;不要在事件参数里放个人信息。
- **数据没收到?** 让做接入的那个 agent 检查测试请求的 HTTP 状态码(`401` 是 key 错了,`503` 是服务繁忙、稍后重试),或者看[排错](DEPLOY.zh-CN.md#排错)。
