# TelemetryLite — 设计文档

[English](DESIGN.md) | 简体中文

> 状态:已实现并发布(见 Releases)。本文描述**实际实现**;最后一节列出有意暂未实现的内容。
> 目标:Rust 单二进制 + SQLite 的轻量自托管数据后端,面向 iOS / Android 等 App:使用统计上替代 **TelemetryDeck**(接收它的 SDK 与 **OTLP/HTTP Logs**),用户填写的内容上替代 **Airtable**(兼容 Airtable 的记录 API,§10)。

## 1. 决策

| 项 | 决定 |
|---|---|
| OTLP 范围 | 只收 **Logs**,LogRecord 视为「事件」。Metrics/Traces 返回成功但丢弃(§4.2) |
| 内部数据模型 | **TelemetryDeck 风格 signal** 宽表,OTLP LogRecord 映射进来 |
| 账户模型 | 单管理员 + 多 App;每个 App 可签发多个写入 key 和多个读取 key |
| 规模 | 自托管单机,日事件最多约 100 万 |
| 隐私 | 不存 IP;GeoIP 在内存中解析,只保存国家 / 地区 / 城市 |
| 接入 | **AI 辅助接入**:界面按 App 生成提示词(已填好服务器地址、App ID、key),编程 agent 照着做完 SDK 集成 |
| 界面语言 | 英文(默认)与中文,页面内可切换;文档与命令行输出也是双语 |
| 记录 | 问卷、评分、反馈以表和记录保存,用同一个写入 key 经**兼容 Airtable** 的 API 写入(§10) |

## 2. 总体架构

```
 iOS / Android App                              浏览器
 ├─ TelemetryDeck SDK ──POST /k/<key>/v2/──┐      │
 └─ OTel SDK ──POST /v1/logs ──────────────┤      │ /api/*  (cookie 会话)
                                           ▼      ▼
                    ┌────────────────────────────────────────────┐
                    │  axum HTTP 服务(单进程)                      │
                    │  ingest:鉴权 → 解码 → 归一化 → 限制           │
                    │        │                                    │
                    │        ▼  有界 mpsc 队列                     │
                    │  writer 线程:批量合并为一个事务写入            │
                    │        │                                    │
                    │  SQLite (WAL) ◄── 管理 API(独立连接)         │
                    │  后台任务:保留期清理、GeoIP 更新               │
                    │  静态页面:web/index.html(include_str!)       │
                    └────────────────────────────────────────────┘
```

- **单写入者**:所有写入经一个线程把队列合并成一个事务落库,避开写锁竞争;管理/查询走独立连接(WAL 允许读写并行)。
- **有界队列 + 背压**:队列满时返回 `503 + Retry-After`,SDK 会重试,内存有上限。
- **全部内嵌**:界面是一个用 `include_str!` 内嵌的 HTML,部署就是一个文件。
- **鉴权不碰 SQLite**:写入 key 放在内存映射里(SHA-256 → app id),key 变化时刷新。

## 3. 数据模型(SQLite)

```sql
CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);      -- 盐、管理员密码哈希
CREATE TABLE app (
  id TEXT PRIMARY KEY,                -- UUID(即 TelemetryDeck 的 appID)
  name TEXT NOT NULL, created_at INTEGER NOT NULL,
  retention_days INTEGER NOT NULL DEFAULT 90
);
CREATE TABLE api_key (
  id TEXT PRIMARY KEY, app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  label TEXT NOT NULL, prefix TEXT NOT NULL,   -- 前 10 位,用于展示
  key_hash TEXT NOT NULL UNIQUE,               -- 十六进制 SHA-256;key 本身高熵,无需 argon2
  created_at INTEGER NOT NULL, revoked_at INTEGER
);
CREATE TABLE signal (
  id INTEGER PRIMARY KEY,
  app_id TEXT NOT NULL, ts INTEGER NOT NULL, received_at INTEGER NOT NULL,   -- unix 毫秒
  type TEXT NOT NULL, user_hash TEXT, session_id TEXT, float_value REAL,
  is_test INTEGER NOT NULL DEFAULT 0,
  app_version TEXT, build TEXT, os TEXT, os_version TEXT, device_model TEXT,  -- 常用维度单独成列
  locale TEXT, sdk TEXT,
  country TEXT, region TEXT, city TEXT,                                       -- 来自 GeoIP,未启用时为 NULL
  payload TEXT NOT NULL DEFAULT '{}'                                           -- 其余参数,JSON
);
CREATE INDEX signal_app_ts   ON signal(app_id, ts);
CREATE INDEX signal_app_type ON signal(app_id, type, ts);
```

- 常用维度单独成列,因为图表最常按它们分组;其余参数留在 `payload`,需要时用 SQLite JSON 函数查询。
- PRAGMA:`journal_mode=WAL`、`synchronous=NORMAL`、`busy_timeout=5000`、`foreign_keys=ON`。
- 保留期:每小时按各 App 的保留天数分批(每批 1 万行)删除过期数据。
- **结构版本**:结构版本存放在 `PRAGMA user_version`(1 = 0.1.8 及以前的所有发布版,之后每次改表结构加 1,各版本加了什么见 `db.rs` 里 `SCHEMA_VERSION` 的注释;版本化之前创建的库是 0,同样接受)。要改表结构,就在 `db.rs` 里提高 `SCHEMA_VERSION` 并在 `MIGRATIONS` 末尾追加一步;启动时按顺序执行尚未应用的步骤,每步一个事务。库的版本**高于**二进制认识的版本时会明确报错并拒绝启动,所以旧版二进制(比如回滚之后)绝不会去动它不认识的结构。`telemetrylite --version` 还会输出 `schema N`,`install.sh` 据此判断这次启动会不会迁移:会迁移就在重启前复制一份数据库,回滚时恢复这份副本。
- 仪表盘查询直接扫带索引的原始表(暂无预聚合,见 §11)。

## 4. 写入入口

### 4.1 TelemetryDeck:`POST /k/<key>/v2/`

已对照 Swift SDK 源码核实:SDK 向 `{baseURL}/v2/`(带 namespace 时为 `/v2/namespace/{ns}/`)发送,请求头只有 `Content-Type`,**没有任何鉴权头**,所以写入 key 放在 base URL 路径里(`https://host/k/<key>/`)。

- 请求体:signal 数组,字段 `appID`、`clientUser`、`sessionID`、`type`、`payload`(字符串字典)、`floatValue`、`isTestMode`(字符串 `"true"/"false"`,也接受布尔)、`receivedAt`(`yyyy-MM-dd'T'HH:mm:ssZ`,时区形如 `+0000`;也接受 RFC 3339)。
- App 由 key 决定,请求体里的 `appID` 被忽略。
- 新版 SDK 每个参数发两个名字(`TelemetryDeck.AppInfo.version` 与已弃用的 `appVersion`)。取新名,旧名作回退,并把重复项从 payload 里去掉。
- **系统噪声过滤**:较新的 SDK 每条信号自动附带约 50 个 `TelemetryDeck.*` 系统参数(日历、无障碍、屏幕尺寸、留存计数等),每条约 1.4 KB。入库时丢弃其中约 30 个(payload 缩到约 350 字节)。保留:维度(版本、build、系统、设备、语言、SDK)以列存放;`RunContext.isTestFlight/isAppStore/isDebug/isSimulator`、`UserPreference.language/region`、`Device.timeZone`;以及 SDK 预设事件(购买、错误、导航等)的全部参数和你自己的参数。过滤发生在 50 个键的上限之前,自定义参数不会被挤掉。

### 4.2 OTLP:`POST /v1/logs`

- **OTLP/HTTP**,支持 `application/x-protobuf` 与 `application/json`,支持 gzip 请求体。不支持 gRPC(移动端更常用 OTLP/HTTP,也省掉 tonic)。
- 鉴权:`Authorization: Bearer <key>`、`x-api-key`,或路径 `/k/<key>/v1/logs`。
- 只用 `prost` 声明所需的 Logs 消息子集(不需要 protoc,也不引入完整的 `opentelemetry-proto`)。
- 映射:

| OTLP | signal |
|---|---|
| `LogRecord.event_name`(无则取属性 `event.name`,再无则字符串 body) | `type` |
| `time_unix_nano`(缺省取 `observed_time_unix_nano`) | `ts` |
| 属性 `user.id` / `enduser.id`(加盐哈希,不原样存) | `user_hash` |
| 属性 `session.id` | `session_id` |
| resource 的 `service.version` / `os.name` / `os.version` / `device.model.*` / `telemetry.sdk.name` | 对应维度列 |
| 其余属性 | `payload` |

- `/v1/metrics`、`/v1/traces` 返回 `200` 并丢弃,避免客户端重试。

### 4.3 通用行为

- 请求体上限 2 MB(解压后最多 8 MB);单次最多 1000 条;单条 payload 最多 50 个键;值超过 1 KB 截断。
- 时间戳与当前相差超过 7 天,视为客户端时钟错误,改用接收时间。
- `user_hash = SHA-256(服务端盐 + app id + 客户端用户标识)`;盐首次启动时随机生成并存入 `meta`。
- 不存 IP(§4.4)。

### 4.4 GeoIP(国家 / 地区 / 城市)

- **数据库:配置了 `TL_IP2LOCATION_TOKEN` 时用 IP2Location LITE DB11(mmdb),否则用 DB-IP "IP to City Lite"(mmdb)。** IP2Location 每月 1 号和 15 号发布,DB-IP 每月发布;两者都由 `maxminddb` 通过内存映射直接读取(空载 RSS 约 10 MB);IP2Location 的 mmdb 沿用 GeoLite2-City 的结构,两者走同一套查询代码。DB-IP 无需账号(CC BY 4.0),但中国数据差:约 8% 的中国 IPv4(运营商按总部登记的整段地址)被定到北京"Jinrongjie"(金融街),大量广东地址被定到广州。在 687 个真实中国客户端 IP 上,它的城市与 IP2Location 一致的只有 28%,国内库(纯真、GeoCN、ip2region)为 50–59%。IP2Location LITE 需免费注册取得 token,许可为 CC BY-SA 4.0。没有选 MaxMind GeoLite2:它需要账号和 license key,EULA 还有更新义务,且一半以上中国 IP 没有城市。
- 体积:解压后约 92 MB(IP2Location)或 127 MB(DB-IP)。想省空间可把 `TL_GEOIP_DB` 指向 Country Lite;代码读取 country/region/city 中存在的字段。
- 默认:不配置 `TL_GEOIP_DB` 也不开自动更新时,不做解析,三列为 NULL。
- 自动更新(`TL_GEOIP_AUTO_UPDATE=true`):IP2Location 用 token 下载 zip(`file=DB11LITEMMDB`)后解出 mmdb;token 无效或下载次数用完时对方返回文字而不是 zip,内容会写进 warn(日志里不出现 token)。启动时没有库就下载;之后有新库该出了就下载,否则一直睡到下一期能出来的时候(下一个 1 号或 15 号的 UTC+8 0 点,或 DB-IP 文件满 30 天时),并在日志里写明下次检查的时间:IP2Location 每月 1 号和 15 号发布,库的构建日期早于最近一个发布日就更新(日期按 IP2Location 所在的 UTC+8 算:2026 年 12 月 15 日那一期构建于当地当天 04:21,按 UTC 还是 14 号;前一天构建的也算这一期);DB-IP 每月发布,文件超过 30 天就更新。两次下载至少隔 6 小时,同一期最多试 4 次(库文件不存在时不限),发布晚了也不会用光 IP2Location 的下载次数。先下载到临时文件,确认能打开后原子重命名并热加载。失败只记 warn,不影响收数。
- 客户端 IP:取 TCP 对端地址;仅当对端是回环地址或在 `TL_TRUSTED_PROXY` 中时,才信任 `X-Forwarded-For` / `X-Real-IP`。私网和回环地址跳过。客户端自报的位置属性不采信。DB-IP 的城市名常带区县后缀(`San Francisco (South Beach)`),入库时去掉;城市分布在统计时对旧数据也去掉后缀,保证同一座城市只算一项。
- 署名:README 标注 IP2Location LITE 与 DB-IP.com;管理界面页脚显示当前所用的数据源(有 token 时为 IP2Location LITE,否则为 DB-IP)和库的构建日期,没加载库时不显示。

## 5. Key 与认证

**写入 key(给 SDK)**:`tl_<32 字节随机 base64url>`;创建时只显示一次,库里只存 SHA-256。每个 App 可有多个(每个都必须有名称,界面默认建议当前时间),随时可吊销,只能写入该 App。鉴权就是查内存映射。

**管理端**:单管理员。密码首次启动时生成并在日志里打印一次,或由 `TL_ADMIN_PASSWORD` 指定(每次启动都生效,忘记密码也用它重置);库里存 argon2 哈希。登录后发 `HttpOnly; SameSite=Strict` cookie(`X-Forwarded-Proto` 为 https 时加 `Secure`),内容是不透明随机 token;会话存内存、有效 30 天、重启后失效。登录失败延迟 0.5 秒,并由 nginx 限速。TLS 由 nginx 终结(§9)。

读取 key(供分析工具和 AI agent 使用):同一张表(`api_key.kind = 'read'`,schema 版本 2,旧 key 迁移为 `write`),前缀 `tlr_`,绑定一个 App,只显示一次,可吊销。内存映射为 `hash → (app id, 是否读 key)`:写入接口拒绝读 key(`403`),`/r/v1/*` 拒绝写入 key(`403 wrong_key_type`),两类 key 互相不能越权。读取 key 通过 `Authorization: Bearer` 发送(不放路径里),访问不了 `/api/*`。

### 5.1 读取 API(`/r/v1`)

`GET /r/v1/`(自描述)、`/overview`(总量及与上一周期对比、趋势、热门事件、分布、错误、按周留存)、`/events`(原始事件,`where=字段:值`,游标翻页)、`/query`(指标 × 最多 3 个分组字段 × 时间粒度)。完整说明见 [docs/READ_API.zh-CN.md](docs/READ_API.zh-CN.md)。

- 为 agent 设计:自描述、每个响应带 `meta`、拒绝未知参数、错误为 `{error, message, hint}`、ISO 8601 时间、可选 `csv` / `md` 输出、不静默截断(`truncated`、`next_cursor`)。
- 天然安全:没有原始 SQL;字段走白名单,`payload.<key>` 作为 JSON 路径参数绑定,过滤值也是绑定参数。
- 保护写入路径:查询使用独立连接和 `PRAGMA query_only`,最多同时 4 个,5 秒后通过 SQLite 的 interrupt 取消;每个 key 每分钟 120 次请求(内存计数)。

## 6. 管理界面

一个 HTML 文件,原生 JavaScript,内联 SVG 图表,明暗主题跟随系统。

- **登录**、**App 列表**与新建。
- **平台筛选**:当一个应用里出现多个平台的数据时(`os` 列:`iOS`、`Android` 等——Swift SDK 发 `iOS`/`macOS`/…,Kotlin SDK 发 `Android`,OTLP 取 `os.name`;写入时统一大小写),每个数据页和事件页的工具栏都会出现「平台」下拉。所有统计接口都接受可选的 `platform` 参数(作为 SQL 参数绑定,绝不拼进查询);`/api/apps/{id}/platforms` 列出最近 90 天出现过的平台。选择在浏览器会话内记住。页头的数字始终是整个应用的。iOS + Android 推荐用「一个应用 + 平台筛选」;只有想要完全独立的 key、保留期和仪表盘时才拆成两个应用。
- **页头**:App 切换下拉,以及最近 90 天正式数据的三个关键数字:用户、最常用 SDK、错误数。
- **概览**:时间范围(24 小时 / 7 / 30 / 90 天)、正式/测试数据(横幅提示另一种数据有多少事件被隐藏,可一键切换)、指标卡(最近 1 小时用户、活跃用户、事件、会话)、活跃用户折线图与事件数柱状图、**按周留存队列**(最近 8 周,周一起算)、**App 版本随时间变化**(用户占比,前 8 个版本)、带用户数的热门事件,以及按 App 版本、系统版本、设备型号、语言、国家(界面上按界面语言显示国家名,用浏览器自带的 `Intl.DisplayNames`)、城市的分布。图表有网格线和类似 TelemetryDeck 的悬浮卡片(粗体日期,每个系列一行:彩色圆点、名称、加粗数值;堆叠图显示各系列占比(保留两位小数),并**聚焦鼠标所在位置的系列**:它在每一列里都保持原色,其他系列淡化,对应的图例项和卡片行被强调;被悬停的列会高亮);留存热力图有自己的悬浮卡片(保留两位小数的留存率及第几周、该队列首次出现的那一周、具体人数);缺失的时间桶补零,按浏览器本地时区分桶。
- **用户**:每日新用户与新/回访用户对比。用户的第一条事件出现在已存储数据里的那一天算作新用户(所以过期清理之后,早已不活跃的用户可能再次被算作新用户)。
- **事件类型**:所有事件类型及其用户数、事件数、最近一次时间;点击名称跳到按该事件过滤的事件页。
- **错误**:趋势,以及按错误 id 和类别汇总的表格,数据来自 SDK 预设的 `TelemetryDeck.Error.occurred` 事件。
- **事件**:最近的原始事件(正式和测试一起显示,也可只看其一,选择记在浏览器里)、按事件名模糊过滤(不区分大小写的子串,边输入边过滤)、每条事件前有按用户 hash 生成的彩色方块(同一用户同色,悬停显示 hash,点击只看该用户)、时间下方显示用户当地时间(取 SDK 上报的 `Device.timeZone`,没有时按国家/城市推断并标 ≈)、自定义参数直接展示、`TelemetryDeck.*` 系统参数折叠。
- **测试数据规则**:在事件页可以把一个用户标为测试用户,也可以连同所有相同设备一起标(机型加屏幕分辨率,后者在 SDK 有上报时才用)。规则存在 `test_rule` 表;写入线程在自己的事务里对新事件套用,增删规则时再分小批更新已存事件。查询仍只看 `signal.is_test`;`signal.test_by_rule` 记下哪些事件是被规则从正式改成测试的,所以移除规则只恢复这些,不会动 App 自己上报的测试事件。表格记录不受影响。
- **特别关注的事件**:每个 App 最多 20 个事件类型(`app.watched_events`,JSON 数组,schema 版本 6),在设置里填写,按事件名完全匹配。概览的热门事件始终包含它们(排不进前 20 时带上实际计数或 0 追加进去;统计接口给它们标 `"watched": true`),并用橙色粗体显示;事件类型页也用橙色粗体;事件页把它们的行加高亮底色、事件名加粗。读取 API(`/r/v1/overview`)不受影响。
- **设置**:读取 key 管理和给 AI agent 的**分析提示词**(已填好服务器地址和读取 key,见 §5.1);重命名、数据保留天数、写入 key 管理(只显示一次并附接入代码片段、吊销)、**AI agent 接入提示词**(按界面语言,自动填入浏览器当前的服务器地址、App ID,以及签发后的写入 key;文本写在 `web/index.html` 里,需与 `docs/AGENT_PROMPT*.md` 保持同步)、删除 App。
- **刷新**:手动「刷新」按钮(默认)和可选的自动刷新(10 秒 / 30 秒 / 1 分钟 / 5 分钟,选择记在浏览器里)。两者都只重新请求数据并原地更新;后台标签页时自动刷新暂停,请求不会重叠;事件页没有新事件时不动 DOM,已展开的参数不会被折叠。
- **语言**:默认英文,页头可切换中文,选择记在 `localStorage`。

## 7. 代码结构

```
src/main.rs      启动、环境变量配置、路由、优雅停机、保留期任务
src/db.rs        表结构、writer 线程、过期清理
src/ingest.rs    TelemetryDeck 与 OTLP 入口、归一化、限制
src/admin.rs     /api/*:会话、App、key,以及统计 / 用户 / 留存 / 版本 / 错误 / 事件查询
src/read.rs      /r/v1/*:读取 key 认证、限流、describe / overview / events / query
src/geo.rs       mmdb 加载(热替换)、下载与更新
src/i18n.rs      日志语言(英文 / 中文)
web/index.html   整个管理界面
scripts/         install.sh(服务器安装)、deploy.sh(从源码部署)、release.sh(本机交叉编译)、regress.py(黑盒回归测试)
.github/workflows/ci.yml   每次推送跑测试;v* 标签触发发布构建
```

主要依赖:`axum`、`tokio`、`rusqlite`(bundled)、`prost`、`serde_json`、`flate2`、`argon2`、`sha2`、`maxminddb`、`ureq`、`tracing`。发布的二进制约 5 MB(strip + LTO),musl 静态链接。

## 8. 配置(环境变量)

`TL_LISTEN`(默认 `127.0.0.1:8888`)、`TL_DB_PATH`(`./telemetrylite.db`)、`TL_ADMIN_PASSWORD`、`TL_GEOIP_DB`、`TL_GEOIP_AUTO_UPDATE`(默认 false)、`TL_IP2LOCATION_TOKEN`(自动更新改用 IP2Location LITE)、`TL_TRUSTED_PROXY`(额外受信的反代 IP,不支持 CIDR)、`TL_LANG`(`zh` 时日志为中文)。

## 9. 部署与发布

- 前面放 nginx:终结 HTTPS、限制请求体大小、给 `/api/login` 限速,并用 `X-Forwarded-For` 传真实客户端 IP(覆盖而非追加)。服务只监听 `127.0.0.1`。
- **`scripts/install.sh`**(从 GitHub Release 获取,`curl | sh` 运行):探测系统、CPU(x86_64 / aarch64)、权限、下载工具、systemd、端口占用和反向代理,打印部署计划,用 `SHA256SUMS` 校验二进制,然后安装、升级或卸载。带 `--domain` 时写入 nginx 配置并申请 Let's Encrypt 证书。输出为双语(默认英文,系统语言为中文或 `--lang zh` 时为中文)。`--dry-run` 不做任何修改。
- **更新**:`install.sh` 是幂等的。只要存在二进制或 service 文件就按更新处理:把已安装二进制的 SHA-256 与发布版 `SHA256SUMS` 里的比较(相同就什么都不做,`--force` 可覆盖),把旧二进制备份为 `telemetrylite.prev`,重启,等待服务响应,**不响应就回滚**到 `.prev`(这次升级会迁移数据库时,数据库也恢复到升级前的副本)。已有设置(端口、GeoIP、语言)从 service 文件里读回;与安装脚本当前会生成的内容不同的 service 文件会被保留并提示(`--rewrite-unit` 可重新生成)。没有 systemd 时只替换二进制。
- **CI**(`.github/workflows/ci.yml`):`test`(单元测试)与 `regress`(shellcheck、`install.sh --dry-run`、不开 LTO 的 `ci` 配置构建,以及 `scripts/regress.py --spawn`——它启动真实二进制,检查写入、统计、隐私(包括原始 IP 不会落库)、key、平台筛选与管理 API)并行运行。`main` 上每次推送和每个标签还会运行 `build`:用 `cargo-zigbuild` 并行交叉编译 x86_64 与 aarch64 的 musl 二进制(这样发布路径始终被验证,构建缓存也保持热),并**对 x86_64 产物再跑一遍回归测试**。只有 `v*` 标签才会运行 `publish`,且要求 `test`、`regress` 和两个架构的编译全部通过:创建 Release,附上二进制、`SHA256SUMS` 与 `install.sh`(已写入仓库名)。标签必须等于 `Cargo.toml` 里的版本(版本号的唯一来源),否则构建失败。缓存(`rust-cache`)和取消被取代的运行让它保持较快。
- **从源码部署**:`scripts/deploy.sh user@host [域名]` 在本机交叉编译,并在远端运行 `install.sh`。

## 10. 记录:问卷、评分与反馈

> 状态:已在 0.3.0 发布(里程碑见 §10.8)。使用说明见 [docs/RECORDS.zh-CN.md](docs/RECORDS.zh-CN.md)。

App 还需要收集少量、由人填写的结构化数据:App 内意见反馈、星级评分、问卷答案。现在这类数据通常经 REST API 发到 Airtable,只写令牌直接打包在 App 或网页里。TelemetryLite 在事件之外增加**表与记录**,用**同一个写入 key** 访问,API **兼容 Airtable records API 的新建、列出、更新和 upsert 操作**,这样的客户端改服务器地址和令牌即可切换。删除、读取单条记录和 meta API 不提供(§10.3、§10.7)。

### 10.1 为什么单独建模

| | signal(事件) | record(记录) |
|---|---|---|
| 量级 | 每天最多约 100 万 | 每天几条到几千条 |
| 可修改 | 否 | 是(管理员设置状态、标签、备注) |
| 保留 | 按 App 的 `retention_days` | 按表设置;默认永久保留,受 App 配额约束 |
| 结构 | 宽表 + `payload` | 每张表有自己的字段定义 |
| 文本值 | 截断到 1 KB | `long_text` 最长 10 KB |
| 写入确认 | 入队即确认 | **提交后才确认**(§10.4) |

记录与 signal 共用 App、key、单写线程、GeoIP 和 `user_hash`。最后一项是把两者放在同一个服务里的意义:反馈能和同一用户的事件关联起来(「打 1 星的人遇到过什么问题?」)。

### 10.2 数据模型(schema 版本 3)

下面的 SQL 是追加到 `db.rs` 里 `MIGRATIONS` 的一个新步骤(版本 2 → 3),`SCHEMA_VERSION` 改为 3。`SCHEMA`(版本 1 的基础结构)不变;新数据库同样会执行每一步,所以每条语句都只执行一次,且与新的 `user_version` 在同一步的事务里提交;旧二进制照旧拒绝已升级的数据库(§3)。

```sql
CREATE TABLE record_table (
  id TEXT PRIMARY KEY,                         -- tbl + 14 位随机 base62 字符
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  title TEXT,                                  -- 界面里显示的名字
  fields TEXT NOT NULL DEFAULT '[]',           -- JSON 字段定义(见下)
  mode TEXT NOT NULL DEFAULT 'open',           -- open | strict
  retention_days INTEGER,                      -- NULL = 永久保留
  record_count INTEGER NOT NULL DEFAULT 0,     -- 每次插入 / 删除都在同一事务里维护,
  bytes INTEGER NOT NULL DEFAULT 0,            --   检查配额时不用扫记录
  created_at INTEGER NOT NULL,
  UNIQUE(app_id, id)                           -- 供下面的复合外键引用
);
CREATE TABLE record_table_name (               -- URL 如何定位一张表;一张表可以有多个名字
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  base_id TEXT NOT NULL,                       -- 路径中的 {baseId}
  name TEXT NOT NULL,                          -- 路径中的 {tableIdOrName}:Airtable 表 id 或表名
  table_id TEXT NOT NULL,
  PRIMARY KEY(app_id, base_id, name),
  FOREIGN KEY(app_id, table_id) REFERENCES record_table(app_id, id) ON DELETE CASCADE
);                                             -- 名字只能指向本 App 的表
CREATE TABLE record_request (                  -- Idempotency-Key 回放(§10.4),保留 24 小时
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  idem_key TEXT NOT NULL, fingerprint TEXT NOT NULL,   -- 整个请求的 SHA-256(§10.4)
  record_ids TEXT NOT NULL,                    -- 新建记录 id 的 JSON 数组;响应由它们重建
  created_at INTEGER NOT NULL,
  PRIMARY KEY(app_id, idem_key)
);
CREATE INDEX record_request_created ON record_request(created_at);
CREATE TABLE record (
  id TEXT PRIMARY KEY,                         -- rec + 14 位随机 base62 字符(Airtable 的格式)
  table_id TEXT NOT NULL REFERENCES record_table(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,   -- unix 毫秒
  source TEXT NOT NULL,                        -- client | admin
  user_hash TEXT, session_id TEXT,             -- 可选,哈希方式与 signal 相同(§10.5)
  is_test INTEGER NOT NULL DEFAULT 0,
  country TEXT, region TEXT, city TEXT,        -- GeoIP,与 signal 相同;不存 IP
  fields TEXT NOT NULL DEFAULT '{}'            -- 以字段名为键的 JSON 对象
);
CREATE INDEX record_table_created ON record(table_id, created_at, id);
-- 按 App 的设置,与 retention_days 一样持久化
ALTER TABLE app ADD COLUMN record_limit INTEGER NOT NULL DEFAULT 100000;
ALTER TABLE app ADD COLUMN record_bytes_limit INTEGER NOT NULL DEFAULT 209715200;   -- 200 MB
ALTER TABLE app ADD COLUMN auto_create_tables INTEGER NOT NULL DEFAULT 1;
```

字段定义:`{"name", "type", "title"?, "required"?, "admin_only"?, …类型选项}`。类型:

| type | 值 | 选项 |
|---|---|---|
| `text`、`long_text` | 字符串 | `max_len`(默认 1 KB / 10 KB) |
| `number` | 数字 | `min`、`max` |
| `rating` | 整数 | `min`、`max`(默认 1–5;NPS 用 0–10) |
| `single_select`、`multi_select` | 字符串 / 字符串数组 | `options` |
| `checkbox` | 布尔 | |
| `date` | `YYYY-MM-DD`(真实存在的日期)或 RFC 3339 时间戳 | |
| `email`、`url` | 字符串,校验格式 | |

- **open**(默认):表在第一次写入时创建(建在该请求的 base id 和表名下),字段在第一次收到它的值时创建。类型按这个值推断:字符串 → `text`,数字 → `number`,布尔 → `checkbox`,字符串数组 → `multi_select`。之后的值必须符合该类型(带 `typecast` 时,数字字段也接受 `"4"`)。open 模式只会放宽类型:`text` 字段收到超过 1 KB 的字符串时变为 `long_text`。管理员可以修改字段的类型或选项,只影响之后的写入。
- **strict**:字段定义由管理员确定;未知字段、类型不符、超出范围的值、未知选项一律 `422` 拒绝。
- 两种模式下,标记为 `required` 的客户端可写字段都必须出现且非空(空字符串算缺失);否则以 `422` 拒绝,批量请求整批拒绝。`required` 与 `admin_only` 不能同时设置(管理 API 会拒绝),所以表永远不会变得无法写入。
- **open 模式信任第一个写入者。** 写入 key 是公开的,任何人都可以抢先写入,定下字段类型(把评分当字符串发,它就成了 `text`),或者塞垃圾字段直到上限。open 模式是给起步用的;真实数据进来之后,管理员**锁定这张表**:一个操作,保留当前字段并切到 strict(表里一有记录,Tables 页就会提示)。锁定前后,管理员都可以改正推断错的类型、删除垃圾字段(删除字段会把它的值从所有记录里去掉)。
- `admin_only` 字段(状态、标签、备注)在界面里添加,客户端永远不能写,所以客户端改不了一条记录的处理结果。
- 字段名创建后不可改(记录按名字存值);设置了 `title` 时界面显示 `title`。无论字段由客户端还是管理员创建,名字都是 1 到 255 字节、不能全是空白、不含双引号、反斜杠和控制字符,所以每个字段都能用于 `sort`。空字符串视为空值、不存储,与 Airtable 一致。
- 防止公开 key 被滥用的上限:每个 App 最多 50 张表,每张表最多 100 个字段,每条记录最多 50 个字段。自动建表是 App 的一个设置,默认开启;App 的表都建好后可以关掉,这样泄露的 key 也耗不光表数上限。
- **每个 App 的配额**:默认 10 万条记录、200 MB 字段数据,可在 App 设置里修改。记录的每一种改动都在同一事务里更新 `record_count` / `bytes`:客户端插入、管理员编辑(按新旧 `fields` 的差值)、删除字段、合并表、保留期清理。只有客户端写入要过配额检查,在插入事务里进行;会超出配额的写入整体拒绝,返回 `422 RECORD_LIMIT_REACHED`。管理员编辑从不被拒,但计入用量。记录默认永久保留,所以限制磁盘占用的是配额,而不是保留期。
- 改表结构就是对 `record_table.fields` 读-改-写;写线程和管理 API 都在 `BEGIN IMMEDIATE` 事务里做,自动加字段和管理员编辑不会互相覆盖。
- 删除 App 会删除它的表、表名、记录和幂等记录(`ON DELETE CASCADE`)。每小时的保留期清理任务也会清理设置了 `retention_days` 的表里的过期记录(同时更新 `record_count` / `bytes`),以及超过 24 小时的 `record_request` 行。

### 10.3 兼容 Airtable 的 API(`/v0`)

```
POST      /v0/{baseId}/{tableIdOrName}              新建记录          写入 key
GET       /v0/{baseId}/{tableIdOrName}              列出记录          读取 key
PATCH/PUT /v0/{baseId}/{tableIdOrName}              更新记录、upsert  写入 key
PATCH/PUT /v0/{baseId}/{tableIdOrName}/{recordId}   更新一条记录      写入 key
OPTIONS   /v0/*                                     CORS 预检         无需 key
```

- **认证**:`Authorization: Bearer <key>`。App 由 key 决定;`baseId` 只是该 App 内的一个命名空间,不授予任何权限。读取 key 不能 `POST`,写入 key 不能 `GET`(`403`)。写入 key 打包进 App 或放在网页上就等于公开,所以**它永远不能读、列出或删除记录**,也只能修改它能指明的记录(见下面的「更新」)。
- **表**:在 `record_table_name` 里精确查找 `(baseId, tableIdOrName)`,所以两个 base 里的同名表仍是两张表,与 Airtable 一致。`tblXXXXXXXXXXXXXX`(迁移过来的客户端保留的 Airtable 表 id)和 `Ratings` 都能用。自动建表开启时,`POST` 遇到不存在的组合会新建一张表。`GET` 从不写任何东西:表不存在就返回 `404 NOT_FOUND`。Airtable 允许同一张表既用 id 又用名字访问;这里每种写法第一次都会各建一张表,所以客户端两种写法都用时,管理员要把第二种写法加为同一张表的另一个名字(界面提供这个操作,也能合并误建的两张表)。
- **新建,支持 Airtable 的两种格式**:
  - 单条:`{"fields": {...}, "typecast"?: bool}` → `200 {"id": "rec…", "createdTime": "2026-11-24T08:00:00.000Z", "fields": {...}}`
  - 批量:`{"records": [{"fields": {...}}, ...], "typecast"?: bool}` → `200 {"records": [...]}`。Airtable 每次最多 10 条;TelemetryLite 最多接受 100 条。
  - 批量是全部成功或全部失败:有一条无效就拒绝整个请求,与 Airtable 一致。
- **列出**:`pageSize`(≤ 100,默认 100)、`offset`(上一页返回的不透明游标)、`fields[]`、`sort[0][field]` / `sort[0][direction]`;默认按创建时间升序(Airtable 不指定 view 时的默认顺序)。任何排序最后都以记录 `id` 作为同值时的次序(同一批记录的创建时间是同一毫秒)。无论按哪个字段排序,`offset` 都很短:只包含最后一条记录的 `id` 和排序参数的哈希,服务端再读回该记录的排序值。所以分页不会重复或漏掉记录,字段值也不会出现在 URL 或代理日志里。如果那条记录已被删除、排序参数变了,或者按字段排序时管理员改过那条记录(它的值已经不能标记上一页的结尾;哈希包含了记录最后一次修改的时间),返回 `422 LIST_RECORDS_ITERATOR_NOT_AVAILABLE`(Airtable 自己用于 offset 失效的错误),客户端从头重新列。响应 `{"records": [{"id", "createdTime", "fields"}], "offset"?}`;带 `X-TL-Test` 发送的记录也包含在内(Tables 页会分开显示)。`filterByFormula`、`view` 等不支持的参数返回 `422` 并提示改用 `/r/v1`,绝不悄悄忽略。列出请求和 `/r/v1` 受同样的保护(§5.1):独立的 `query_only` 连接、最多 4 个并发、5 秒后取消(`504`),以及读取 key 每分钟 120 次的限额(与 `/r/v1` 共用)。按字段排序会读整张表,由记录配额限定其规模。
- **错误沿用 Airtable 的格式**,现有客户端的错误处理继续有效:`{"error": {"type": "...", "message": "..."}}`,包括 `401 AUTHENTICATION_REQUIRED`、`403 INVALID_PERMISSIONS_OR_MODEL_NOT_FOUND`、`404 NOT_FOUND`(表不存在,且自动建表已关闭或表数已达上限)、`422 INVALID_REQUEST_UNKNOWN` / `UNKNOWN_FIELD_NAME` / `INVALID_VALUE_FOR_COLUMN` / `INVALID_RECORDS`、`429 RATE_LIMIT_REACHED`,请求体超过 2 MB 时 `413 INVALID_REQUEST_UNKNOWN`。有两种类型是 TelemetryLite 自己的:`422 RECORD_LIMIT_REACHED`(配额,§10.2)和 `422 IDEMPOTENCY_KEY_REUSED`(§10.4)。另外,写入队列满、或正在解析和排队等待写入的新建请求超过 32 MB 时 `503`(只认 `200` 的客户端本来就会暂存并重试)。
- **更新,沿用 Airtable 的格式**:`PATCH` 只改发来的字段,其余保留;`PUT` 还会清空客户端字段里没发来的那些(`admin_only` 字段保留,它们属于管理员)。值为 `null`(或空)的字段会被清空。单条:向 `/{recordId}` 发 `{"fields": {...}, "typecast"?}`,返回这条记录;批量:`{"records": [{"id", "fields"}], "typecast"?}`,返回 `{"records": [...]}`,整批成功或整批失败,最多 100 条。值的校验与新建相同,`required` 按更新后的记录检查,不能发 `admin_only` 字段,记录保留原来的 `createdTime`,增大的部分计入配额(让记录变小的更新总能通过)。id 不存在时返回 `404 NOT_FOUND`;更新从不建表。
- **谁能更新**:持有公开写入 key 并知道记录 id 的一方。id 是随机的(`rec` + 14 个字符),只会返回给创建这条记录的客户端和读取 key,所以 id 相当于一个凭证。此外,带 `X-TL-User` 发送的记录绑定到这个用户:修改时不带相同的 `X-TL-User` 就返回 `403`。希望用户的记录不被其他持有 key 的人改动的客户端,应当发送 `X-TL-User`。
- **Upsert**:批量 `PATCH` / `PUT` 里带 `performUpsert: {"fieldsToMergeOn": [1–3 个字段名]}`,记录可以不带 id。不带 id 的记录会更新**同一个 `X-TL-User`** 下合并字段值相同的那条记录,没有就新建(匹配到两条返回 `422`)。响应与 Airtable 一样多出 `createdRecords` 和 `updatedRecords`(id 列表)。Upsert 必须带 `X-TL-User`(否则 `422`):如果在全部记录里匹配,任何持有公开 key 的人猜中一个值就能覆盖别人的记录。同一批记录按顺序处理,所以后面的记录可以和同一请求里前面新建的记录合并。Upsert 可以像新建一样建表。
- `Idempotency-Key` 只用于新建;更新和 upsert 发两次,结果的记录相同(§10.4)。
- **不实现**:`DELETE`、`GET /{recordId}`、meta API;以同样的错误格式返回 `405` / `404`。
- **CORS** 只开在 `/v0/*`:`Access-Control-Allow-Origin: *`,方法 `GET, POST, PATCH, PUT`,请求头 `Authorization, Content-Type, Idempotency-Key, X-TL-User, X-TL-Session, X-TL-Test`,`Access-Control-Max-Age: 86400`。这些接口用 Bearer key 认证、不用 cookie,所以是安全的;`/api/*` 仍然不开 CORS。
- **请求体限制**同 §4.3(2 MB,接受 gzip)。

### 10.4 写入链路

- 写线程的通道改为枚举:`Signals(Vec<Signal>)` 或 `Records(RecordBatch, oneshot::Sender<Result<…>>)`。写线程仍然只有一个。
- 写线程按表定义校验这批记录,open 模式下按需建表或加字段,插入记录、提交事务,然后才通过 oneshot 回复。**所以 `200` 表示记录已经落盘。** signal 仍走入队即返回的路径;记录量少,值得等这一下。
- 事务提交成功后,`200` 仍可能丢失(连接断开、客户端放弃等待),这时重试会把记录存两遍。在意这一点的客户端可以带可选的 **`Idempotency-Key`** 请求头(不超过 128 个字符的任意字符串,例如和待发送内容一起保存的 UUID)。请求指纹是决定存什么的全部内容的 SHA-256:方法、base id、表名、解压后的请求体和 `X-TL-*` 请求头。写线程在同一事务里查 `record_request`:已知 key 且指纹相同时,按保存的记录 id 重建并返回原来的响应,不再写入(如果这些记录已经不在了,比如管理员删了表或保留期清掉了它们,就丢弃这个条目,把重试当作新请求处理:返回一个什么都没有的 `200` 会让客户端以为已经存好了);已知 key 但指纹不同(请求体、表、用户或测试标记不同)时返回 `422 IDEMPOTENCY_KEY_REUSED`,所以重复使用的 key 绝不会吞掉另一次提交;新 key 与记录一起保存。只保存指纹和新建记录的 id(回放时由记录重建响应),而且每个新 key 至少创建一条记录,所以条目数受记录配额和限流约束。这种回放不计入单个客户端的限流,所以丢了整批响应的客户端可以立即重试确认。key 保留 24 小时。不带这个请求头时,行为与 Airtable 相同(Airtable 没有这种机制)。
- 写线程不偏向任何一类:记录消息按到达顺序处理,排在正在写入的 signal 批次之后。
- 按 key 加客户端 IP 在内存中限流(IP 只用于计数,从不存储):每分钟 120 条记录,保证一个 100 条的满批次总能通过,超出返回 `429`。

### 10.5 可选扩展(用请求头,body 保持 Airtable 格式)

- `X-TL-User: <id>` → `user_hash`,哈希方式与 signal 的 `clientUser` 完全相同(§4.3)。只有客户端发送的字符串与它的遥测 SDK 所用的用户标识相同时,记录才能和该用户的事件关联;用 TelemetryDeck SDK 时,这意味着要显式设置用户(SDK 默认的用户标识 App 拿不到)。
- `X-TL-Session: <id>` → `session_id`。`X-TL-Test: 1` → `is_test`。
- 三个请求头都是可选的,是 TelemetryLite 自己的扩展;不带它们的请求就是普通的 Airtable 请求。

### 10.6 读取与管理界面

- **管理界面**新增 **Tables** 页:表列表、记录表格(最新在前、分页,测试数据像事件一样默认隐藏;可按一个字段筛选:文本包含该值,数字或选项等于该值,勾选框勾选与否;点汇总里的占比会打开对应的记录;显示记录的用户,点击打开这个用户的事件)、按字段类型的汇总(number 和 rating:均值、每周趋势,rating 另有分布,0–10 时算 NPS;select 和 checkbox:占比;文本:少数几个值反复出现时(平台、版本)显示占比,否则显示最新条目;类型修改前写入的值只要能转换也计入,所以存成文本的 `"8"` 在字段改成 number 后照样算数)、编辑 `admin_only` 字段、字段定义和模式、名称、合并、保留期、删除表、导出 CSV(UTF-8 带 BOM;客户端文本若会被表格软件当公式执行,前面加 `'`)。
- **读取 API**([docs/READ_API.zh-CN.md](docs/READ_API.zh-CN.md)):`GET /r/v1/` 列出表(id、名称、字段及类型、记录数)。`GET /r/v1/records?table=…` 返回记录,每个字段一列(`where=fields.<字段>:<值>` 规则与表格筛选相同,另有 `user`、`country`、`city`;游标翻页;支持 csv 和 md)。`GET /r/v1/query?table=…` 对记录做聚合:`records`、`users`,数字或评分的 `avg` / `min` / `max`,0–10 评分的 `nps`;可按 `fields.<字段>`(多选的每个选项各算一次)、`user`、`country`、`city` 或 `test` 分组,可按时间分桶。不带 `days` 或 `since` 时覆盖全部记录。与事件的关联靠用户:记录和事件都把 `user` 显示为用户哈希的前 12 个字符,事件同样支持 `where=user:<用户>` 和 `group_by=user`。
- **Agent 提示词**:集成提示词有一步处理反馈、评分和问卷,只在项目已经往 Airtable 发记录(这时只改 base URL 和 token)或用户要求时才做(附 Swift 示例;Kotlin 和网页发同样的请求);它要求用 `X-TL-User` 带上遥测的用户 id。分析提示词提到反馈;其余由 `/r/v1/` 说明。

### 10.7 迁移现有的 Airtable 客户端

只有只用到 §10.3 所提供功能的客户端才能不改代码迁移:`POST` 新建(单条或批量、`typecast`)、带 `pageSize`、`offset`、`fields[]`、`sort` 的 `GET` 列出,以及 `PATCH` / `PUT` 更新。upsert 还需要加上 `X-TL-User` 请求头。删除或读取单条记录、使用 meta API、或者列出时用 `filterByFormula` / `view` 的客户端,会收到 `405` / `404` / `422`,必须先改造(列出的场景:分页读全量后在客户端筛选,或改用 `/r/v1`)。

1. 把服务器地址从 `https://api.airtable.com` 换成本服务,路径保持不变(`/v0/{base}/{table}`)。
2. 替换 Airtable 令牌:只写令牌换成写入 key,读取令牌换成读取 key。用同一个令牌既新建又列出的客户端需要两把 key,按调用分别使用:写入 key 是公开的,永远不能读(§10.3)。
3. 如果不同客户端分别用 `tbl…` id 和表名访问同一张表,把第二种写法加为同一张表的名字(§10.3)。
4. 可选:在界面里把需要校验的字段(比如 1–5 的评分)设成对应类型,或把表切到 strict;会重试的客户端带上 `Idempotency-Key`。

Airtable 里已有的数据用 `scripts/import_airtable.py`(只用标准库)复制:它用 Airtable token 读取一张表,经管理 API 写入(`POST /api/apps/{id}/import`,每次最多 100 条)。这个接口和客户端写入一样校验(带 `typecast`),可以建表、可以写 `admin_only` 字段,计入配额,并保留每条记录的 `rec…` id 和 `createdTime`(`source = 'import'`);记录 id 在整个服务器上唯一,所以同一份数据导入另一张表时,改用由原 id 和目标表派生的 id。已经导入过目标表的记录会跳过,所以可以再次运行,只补上新增的记录。Airtable 以对象返回的值转成文本(附件取 URL,协作者取姓名或邮箱);字符串列表(选项、关联记录)保持为列表。

回归测试(`scripts/regress.py`)必须覆盖以下内容,作为 M1 发布的前提:真实客户端用到的请求格式,iOS / Android 的单条反馈、网页问卷带 `typecast` 的批量提交、分页列出、各种错误格式、CORS 预检,以及写入 key 既不能列出记录、也访问不了 `/r/v1`。还包括:两个 base 里的同名表保持独立、加别名后一张表可用两个名字访问、带相同 `Idempotency-Key` 的重试只存一次(同一 key 配上别的请求体、表或 `X-TL-User` 则拒绝)、关闭自动建表、`GET` 不存在的表不会建任何东西、缺少 `required` 字段时整批拒绝、同一批创建的 100 条记录以 `pageSize=10` 分页无重复无遗漏、名字永远解析不到其他 App 的表、上限与自动建表设置重启后仍然有效、锁定的表拒绝垃圾字段而正常提交照常成功、管理员编辑计入配额、配额拒绝写入。

### 10.8 代码结构与里程碑

新增 `src/records.rs`(`/v0` 处理、校验、Airtable 错误映射、CORS);写线程和迁移在 `src/db.rs`;管理接口在 `src/admin.rs`;`/r/v1/records` 和 `/r/v1/query?table=` 在 `src/read/records.rs`;Tables 页在 `web/index.html`;导入在 `scripts/import_airtable.py`。

1. **M1**(已实现):schema v3,`POST` / `GET /v0`,open 模式与锁定表(strict),`required`,`X-TL-*` 请求头,CORS,提交后确认的写入,`Idempotency-Key`,限流,配额与自动建表开关,带锁定操作的只读 Tables 页,回归测试。
2. **M2**(已实现):编辑字段定义(类型、选项、删除),`admin_only` 字段(管理员只能改这类字段,客户端发来的内容永不修改),表名与合并(以目标表的字段定义为准,只有另一张表才有的字段会被加进来;一张表至少保留一个名称),删除表,按字段汇总,CSV 导出,记录保留期。记录表格按字段值筛选移到 M3。
3. **M3**(已实现):显示记录的用户并关联到这个用户的事件(记录表格、事件页、`/r/v1` 里的 `user`),记录表格按字段值筛选,`/r/v1/records` 和 `/r/v1/query?table=`,双语的 agent 提示词和文档,导入脚本。
4. **更新**(已实现):客户端用写入 key 按 id `PATCH` / `PUT` 记录,以及 `performUpsert`(§10.3)。
5. **以后**:附件(截图)、托管的问卷页、用户可见的回复。

## 11. 暂未实现 / 有意跳过

- 预聚合的日统计(目前查询直接扫带索引的原始表,对目标规模足够;变慢了再加汇总表)。
- 按 key 限流(靠背压加 nginx `limit_req`)、key 的 `last_used_at`。
- 自定义查询 / Insight(类似 TelemetryDeck Playground 的查询构建器)、漏斗、导出、用户自定义 Dashboard。
- 界面里修改管理员密码(改 `TL_ADMIN_PASSWORD` 后重启)、会话持久化、多用户与角色。
- `TL_TRUSTED_PROXY` 的 CIDR 支持;Metrics 与 Traces;gRPC;告警;高可用。
