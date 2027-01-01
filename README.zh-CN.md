# TelemetryLite

[English](README.md) | 简体中文

自托管的 App 数据后端:一个 Rust 二进制 + SQLite。用户行为统计上替代 **TelemetryDeck**,用户填写的内容上替代 **Airtable**;每个 App 一个写入 key 两边通用,自带管理界面(中文 / 英文),并提供给 AI agent 用的只读 key。

| 替代 | 你得到的 |
|---|---|
| **TelemetryDeck**(使用统计) | TelemetryDeck SDK(以及 OTLP/HTTP Logs)不改代码直接发到这里:用户、会话、留存、版本、错误、原始事件 |
| **Airtable**(反馈、评分、问卷) | 路径和请求体都相同的 Airtable 记录 API(新建、列出、更新、upsert);「表格」页提供汇总、筛选、字段类型和 CSV 导出;反馈能关联到同一用户的事件;附带导入已有 base 的脚本 |
| 看板和 SQL | 一个 AI agent,通过自描述的读取 API 回答你的问题 |

不替代的部分:把 Airtable 当电子表格手工编辑的用法(视图、公式、关联表、附件、自动化、多人协作)。详见[从 Airtable 能带过来什么](docs/RECORDS.zh-CN.md#与-airtable-对比)。

> **为 AI agent 优化,接入和分析都是。**
> - **接入:** 管理界面生成一段提示词,服务器地址、App ID 和写入 key 都已填好。粘贴给 Claude Code、Codex 或 Cursor,agent 就会添加 SDK、指向你的服务器并验证连通性。
> - **分析:** 签发一个只读 key,粘贴一段很短的提示词,agent 就通过自描述的 API(`/r/v1/`)探索你的数据:它会列出事件类型和自定义参数,附带示例查询和使用指引,拼错参数会被拒绝而不是被猜,每个错误都有 `hint`。不用打开看板,不用安装 MCP,key 只能读一个 App。→ [使用方法](#接入) · [读取 API](docs/READ_API.zh-CN.md)

**从这里开始:简短的[使用手册](docs/MANUAL.zh-CN.md)**:安装、让 agent 接入 App、收集反馈、让 agent 回答你的问题。

- 写入:`/k/<key>/v2/`(TelemetryDeck)、`/v1/logs`(OTLP,protobuf/JSON,支持 gzip)
- 不存 IP;可选 GeoIP(配置免费 token 时用 IP2Location LITE,否则用 DB-IP City Lite)解析国家/地区/城市
- 管理界面:概览(活跃用户与事件、按周留存队列、App 版本随时间变化、热门事件、版本/系统/机型/语言/国家/城市分布)、新用户与回访用户、事件类型、错误、事件浏览器、在各页醒目显示的特别关注事件、API key 管理;测试事件被隐藏时有提示;支持手动刷新(默认)和可选的自动刷新,刷新只重新请求数据
- **给 agent 用的读取 API**:每个 App 的只读 key 加自描述的 JSON API(`/r/v1`),带示例查询、带 `hint` 的结构化错误,以及紧凑的 `md` / `csv` 输出 → [docs/READ_API.zh-CN.md](docs/READ_API.zh-CN.md)
- **一个应用,多个平台**:iOS 和 Android(以及 macOS、watchOS 等)可以共用一个应用和 key;平台筛选(取自 SDK 上报的操作系统参数)让每个页面都能只看某一个平台
- **反馈、评分和问卷**:用同一个写入 key,通过兼容 Airtable 的 API(`/v0`:新建、列出、更新、upsert)写入表和记录;「表格」页提供按字段汇总、筛选、字段类型和 CSV 导出;记录可关联到同一用户的事件;附带从 Airtable 导入已有数据的脚本 → [docs/RECORDS.zh-CN.md](docs/RECORDS.zh-CN.md)
- **AI 辅助接入**:按 App 生成、信息全部填好的提示词,复制给编程 agent 即可(中英文)
- 设计说明见 [DESIGN.zh-CN.md](DESIGN.zh-CN.md)

## 安装

> ## ⚠️ USE ON YOUR OWN RISK
>
> 安装脚本会以 root/sudo 权限修改你的服务器:安装二进制、创建系统用户和 systemd 服务,指定 `--domain` 时还会写入 nginx 配置并向 Let's Encrypt 申请证书(并代你同意其服务条款)。
> `curl | sh` 会直接执行从网络下载的代码,**请先阅读脚本再运行**,并在生产环境使用前做好备份。本项目按 MIT 许可证「按原样」提供,不附带任何担保。
> *This script runs with root privileges and modifies your system. Read it before you run it. No warranty of any kind.*

**推荐方式**:下载 → 阅读 → 先 `--dry-run` 看计划 → 再安装:

```sh
curl -fsSL https://github.com/bones7456/telemetrylite/releases/latest/download/install.sh -o install.sh
less install.sh
sh install.sh --dry-run     # 只探测环境并打印计划,不做任何修改
sh install.sh
```

一行式(风险更高,等同于不看就运行):

```sh
curl -fsSL https://github.com/bones7456/telemetrylite/releases/latest/download/install.sh | sh
```

这是**最小安装**:只装二进制和服务,服务监听 `127.0.0.1:8888`,**不碰 nginx、不申请证书**,外网暂时访问不到。安装完成会打印管理员密码(仅显示一次)。

### 启用 HTTPS(可选):`--domain`

App 上报需要一个带 HTTPS 的公网地址。加上 `--domain` 后,脚本会额外:写入 nginx 反代配置、用 certbot 向 Let's Encrypt 申请证书(**代你同意其服务条款**)。前提:域名已解析到本机、80 端口可从公网访问、已装好 nginx 与 certbot(脚本不会替你装包)。

```sh
sh install.sh --domain telemetry.example.com --email me@example.com   # --email 接收证书到期提醒,可省略
```

不想让脚本动 nginx,也可以自己配反代或用 Caddy;已装服务后重新运行带 `--domain` 的命令即可补配。

脚本先探测环境,再选择部署方式:

| 探测项 | 处理 |
|---|---|
| 系统 / CPU | 仅 Linux;x86_64 与 aarch64 自动选对应二进制,其他直接退出 |
| 权限 | root 直接执行;否则用 `sudo`;两者都没有则退出 |
| 下载工具 | `curl` 或 `wget`;下载后用 Release 里的 `SHA256SUMS` 校验,不通过即中止 |
| systemd | 有:创建专用用户与服务并开机自启;没有:只装二进制,并给出手动启动命令 |
| 已安装? | 是则走**更新**:先把已安装的二进制与发布版比较,已是最新就什么都不做;否则替换二进制(旧的备份为 `telemetrylite.prev`)并重启服务,新版本起不来时**自动回滚**(这次升级会迁移数据库时,连同数据库一起恢复)。保留你的 service 文件与配置;没有 systemd 的机器会提示你自己重启进程 |
| 端口占用 | 默认 8888 被占用时退出并提示 `--port` |
| 反向代理 | 指定 `--domain` 时:有 nginx → 自动配置(含登录限速)并用 certbot 申请 HTTPS;有 Caddy → 只打印配置片段,不改你的 Caddyfile;都没有 → 提示安装命令,不擅自装包 |

选项:`--domain` `--email`(certbot 邮箱)`--version v0.1.0` `--port N` `--no-geoip` `--ip2location-token T`(GeoIP 改用 IP2Location LITE)`--force`(已是最新也重新安装)`--rewrite-unit`(重新生成 systemd service 文件)`--lang en|zh` `--dry-run` `--yes` `--uninstall`(保留数据目录)。**以后更新,重新运行同一条命令即可**;安装完成后会打印管理界面地址和**仅显示一次**的管理员密码。

后续步骤(签发 key、接入 App、备份、排错)见 **[docs/DEPLOY.zh-CN.md](docs/DEPLOY.zh-CN.md)**。

### 发布(维护者)

版本号以 `Cargo.toml` 里的 `version` 为唯一来源(两次发布之间带 `-dev` 后缀)。发布步骤:

```sh
# 1. 把 Cargo.toml 的 version 改成 "0.1.7",并刷新锁文件
cargo build && git commit -am "Release 0.1.7"
# 2. 打标签并推送:标签必须等于 Cargo.toml 的版本,否则 CI 拒绝发布
git tag v0.1.7 && git push origin main v0.1.7
# 3. 发布后开启下一个周期:version = "0.1.8-dev"
```

推送 `v*` 标签触发 GitHub Actions:测试、回归测试与两个架构(x86_64、aarch64 静态二进制)的编译并行进行;回归测试还会对 x86_64 产物再跑一遍;全部通过后才把二进制连同 `SHA256SUMS` 与 `install.sh`(已写入仓库名)发布到 Release。运行中的版本可以用 `telemetrylite --version`、启动日志和页面页脚查看。

从源码部署到自己的服务器:`./scripts/deploy.sh you@server [域名]`(本机交叉编译并上传,需要 zig、cargo-zigbuild)。

## 配置(环境变量)

| 变量 | 默认 | 说明 |
|---|---|---|
| `TL_LISTEN` | `127.0.0.1:8888` | 监听地址,由 nginx 反代 |
| `TL_DB_PATH` | `./telemetrylite.db` | SQLite 文件 |
| `TL_ADMIN_PASSWORD` | 首次随机生成 | 设置后每次启动都以它为准 |
| `TL_GEOIP_DB` | 空 | mmdb 路径;不配置则不解析地理位置 |
| `TL_GEOIP_AUTO_UPDATE` | `false` | `true` 时自动下载并保持 GeoIP 库最新:配置了 `TL_IP2LOCATION_TOKEN` 时用 IP2Location LITE DB11(默认存 `./ip2location-lite-db11.mmdb`,每月 1 号和 15 号发布后更新),否则用 DB-IP City Lite(`./dbip-city-lite.mmdb`,每月更新) |
| `TL_IP2LOCATION_TOKEN` | 空 | 在 [ip2location.com](https://www.ip2location.com) 免费注册取得的下载 token。IP2Location 对中国城市准得多(DB-IP 会把大量运营商地址定到北京金融街 Jinrongjie) |
| `TL_TRUSTED_PROXY` | 空 | 额外受信反代 IP(逗号分隔);回环地址始终受信,用于读取 `X-Forwarded-For` |

## 接入

在管理界面「设置」中签发写入 key(只显示一次),界面会给出接入片段。

**让 AI 编程 agent 代劳(推荐)。** 在管理界面打开你的 App → 设置 →「让 AI agent 完成接入」:

1. 签发一个写入 key。下方的提示词会自动填入本服务器地址、App ID 和新 key。
2. 点「复制提示词」。
3. 在你的 App 仓库根目录,粘贴给 Claude Code、Codex、Cursor 或任何编程 agent。

agent 会识别你的平台、添加 SDK、指向你的服务器、构建项目,并用一条测试事件确认 key 可用。手动使用的同一段提示词见 **[docs/AGENT_PROMPT.zh-CN.md](docs/AGENT_PROMPT.zh-CN.md)**。

也可以手动接入:

**TelemetryDeck SDK(Swift)**

```swift
let config = TelemetryDeck.Config(appID: "<app id>", baseURL: URL(string: "https://telemetry.example.com/k/<key>/")!)
TelemetryDeck.initialize(config: config)
```

**OpenTelemetry**

```
OTEL_EXPORTER_OTLP_LOGS_ENDPOINT=https://telemetry.example.com/v1/logs
OTEL_EXPORTER_OTLP_LOGS_PROTOCOL=http/protobuf
OTEL_EXPORTER_OTLP_HEADERS=Authorization=Bearer <key>
```

LogRecord 映射:`event_name`(或属性 `event.name`,或 body)→ 事件名;`user.id`/`enduser.id` → 匿名用户(加盐哈希后存储);`session.id` → 会话;Resource 的 `service.version`、`os.*`、`device.model.*` → 维度列;其余属性进 payload。Metrics/Traces 直接返回成功并丢弃。

## 反馈、评分和问卷

把用户填写的内容(App 内反馈、星级评分、问卷回答)用 App 的写入 key、按 Airtable 的格式发到 `/v0/{base}/{table}`;表和字段会由第一条记录自动创建:

```sh
curl -X POST https://telemetry.example.com/v0/myapp/Feedback -H "Authorization: Bearer tl_…" \
  -H "Content-Type: application/json" -d '{"fields": {"Rating": 5, "Comment": "很好用"}}'
```

现在对接 Airtable 的客户端,改一下服务器地址和令牌即可切换;`scripts/import_airtable.py` 可以复制已有数据。「表格」页显示记录、按字段的汇总、字段类型和 CSV 导出。详情、限制以及与 Airtable 的差异见 **[docs/RECORDS.zh-CN.md](docs/RECORDS.zh-CN.md)**。

## 让 AI agent 分析数据

在设置 →「读取 API key」签发**读取 key**(`tlr_…`,只读,绑定一个 App),在「让 AI agent 分析数据」点「复制提示词」,粘贴给 Claude Code、Codex 或任何能执行 `curl` 的 agent,再补上你的问题。agent 从 `GET /r/v1/` 开始,它会说明这个 App 的数据和所有接口,然后使用 `/r/v1/overview`、`/r/v1/query` 和 `/r/v1/events`,反馈和问卷回答用 `/r/v1/records`。详情见 **[docs/READ_API.zh-CN.md](docs/READ_API.zh-CN.md)**。

## 数据与隐私

- 不存原始 IP;客户端用户标识入库前再加盐哈希。
- 每个 App 可设数据保留天数(默认 90),后台每小时清理。
- 为节省存储,TelemetryDeck SDK 每条信号自动附带的约 30 个系统参数(日历、无障碍、屏幕尺寸、留存计数等)在入库时被丢弃。App 版本、系统、设备型号、语言保留为维度列;你自己的参数以及 SDK 预设事件(购买、错误、导航等)自带的参数都会保留。

## 开发

```sh
cargo test
TL_LISTEN=127.0.0.1:8899 TL_ADMIN_PASSWORD=pw cargo run

# 黑盒回归测试:在空闲端口上用临时数据库启动二进制并测试
cargo build --release && python3 scripts/regress.py --spawn target/release/telemetrylite
```

CI 在发布任何东西之前都会跑同一套回归测试(见 [DESIGN.zh-CN.md](DESIGN.zh-CN.md))。

## 许可证

MIT。本产品包含来自 [ip2location.com](https://www.ip2location.com) 的 IP2Location LITE 数据(CC BY-SA 4.0);未配置 IP2Location token 时,IP 地理位置数据来自 [DB-IP.com](https://db-ip.com)(CC BY 4.0)。
