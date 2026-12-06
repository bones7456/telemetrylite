# 表与记录:替代 Airtable

[English](RECORDS.md) | 简体中文

很多 App 把 App 内反馈、星级评分、问卷回答都存到 Airtable。TelemetryLite 可以接替这个角色:这些内容是**表**里的**记录**,用和遥测**同一个写入 key**,通过 **Airtable 的记录 API**(新建、列出、更新、upsert,路径和请求体都相同)发送。现在对接 Airtable 的客户端,改一下服务器地址和令牌就能切换,已有数据用 `scripts/import_airtable.py` 搬过来。此外,每条记录都能关联到同一个用户在 App 里的行为,AI agent 也能直接读取和总结这些记录。

- [与 Airtable 对比](#与-airtable-对比)
- [快速开始](#快速开始)
- [写入记录](#写入记录):新建、更新、upsert、可选请求头、错误
- [表和字段](#表和字段):自动建表、字段类型、锁定表结构
- [key 与安全](#key-与安全)
- [表格页](#表格页)
- [读取记录](#读取记录)
- [从 Airtable 迁移](#从-airtable-迁移),包括导入脚本
- [限制](#限制)

## 与 Airtable 对比

| Airtable | TelemetryLite |
|---|---|
| 通过 API 新建、列出、更新、upsert 记录 | 请求和响应都相同(upsert 还需要 `X-TL-User`) |
| 通过 API 删除记录、读取单条记录,meta API | 不提供 |
| 列出时用 `filterByFormula`、视图 | 不提供;在表格页筛选,或通过读取 API 查询 |
| 文本、数字、评分、选项、勾选框、日期、邮箱、网址字段 | 相同,在「字段」页设置 |
| 附件、关联记录、公式、查找、协作者字段 | 不提供(导入时转成文本) |
| 手动编辑任意单元格、添加行、在界面里建表 | 记录由客户端写入;管理员只编辑「仅管理员」字段(状态、备注)和表结构。表随第一条记录自动出现 |
| 网格、筛选、界面和图表 | 带筛选的记录表格,按字段汇总(均值、每周趋势、分布、NPS、占比),CSV 导出 |
| AI 字段、自动化 | 用读取 key 的 AI agent 来总结、分组、对比 |
| 多人协作 | 一个管理员 |
| — | 每条记录都能关联到同一用户的使用事件 |
| 按席位和记录数收费的套餐 | 你自己的服务器,配额由你决定 |

## 快速开始

1. 在管理界面打开 App → 设置,签发一个**写入 key**(`tl_…`,就是遥测用的那种);如果要在代码里列出记录,再签发一个**读取 key**(`tlr_…`)。
2. 发一条记录。表和字段会由第一条记录自动创建:

   ```sh
   curl -X POST "https://telemetry.example.com/v0/myapp/Feedback" \
     -H "Authorization: Bearer tl_…" -H "Content-Type: application/json" \
     -d '{"fields": {"Rating": 5, "Comment": "很好用", "AppVersion": "3.1.2"}}'
   # → {"id": "recXXXXXXXXXXXXXX", "createdTime": "2026-12-06T08:00:00.000Z", "fields": {...}}
   ```

3. 打开 App →「表格」→ Feedback,查看记录、每个字段的汇总,并设置字段类型。

路径和 Airtable 一样是 `/v0/{base}/{table}`。`base` 只是 App 内给表分组的名字(除 `meta` 外任意字符串;迁移过来的客户端保留它的 `app…` id 即可);属于哪个 App 由 key 决定。

## 写入记录

所有写入都在 `Authorization: Bearer tl_…` 里带**写入 key**,请求体是 JSON(可以用 `Content-Encoding: gzip` 压缩)。一个请求要么全部成功,要么全部失败:只要有一条记录不合法,就什么都不存,错误信息会指出是哪一条(`record 2: …`)。

### 新建:`POST /v0/{base}/{table}`

```json
{"fields": {"Rating": 4, "Comment": "…"}}                              // 一条 → 返回这条记录
{"records": [{"fields": {...}}, {"fields": {...}}], "typecast": true}  // 最多 100 条 → {"records": [...]}
```

记录存好之后才返回 `200`。`typecast: true` 时会尽量转换值的类型(见[字段类型](#字段类型)),与 Airtable 相同。

### 更新:`PATCH` / `PUT`

```json
PATCH /v0/{base}/{table}/{recordId}   {"fields": {"Status": "fixed"}}                 → 返回这条记录
PATCH /v0/{base}/{table}              {"records": [{"id": "rec…", "fields": {...}}]}  → {"records": [...]}
```

- `PATCH` 只改发来的字段,其余保留;`PUT` 还会清空客户端字段里没发来的那些。
- 值为 `null`、`""`、`[]` 或 `false` 的字段会被清空。
- 记录保留原来的 id 和 `createdTime`;值的校验与新建相同,更新后 `required` 字段仍必须有值。
- 管理员设置的字段(`admin_only`,比如处理状态)不能发,`PUT` 也不会清空它们。
- id 不存在时返回 `404`。更新从不建表。

### Upsert:`performUpsert`

```json
PATCH /v0/{base}/{table}
X-TL-User: user-123
{"performUpsert": {"fieldsToMergeOn": ["Question"]},
 "records": [{"fields": {"Question": "nps", "Score": 9}}]}
→ {"records": [...], "createdRecords": ["rec…"], "updatedRecords": []}
```

不带 id 的记录会更新**这个用户**名下 `fieldsToMergeOn` 字段(1 到 3 个)值相同的那条记录,没有就新建;匹配到两条返回 `422`。与 Airtable 不同,**upsert 必须带 `X-TL-User` 请求头**(不带返回 `422`):写入 key 是公开的,如果在所有人的记录里匹配,任何人猜中一个值就能覆盖别人的记录。

### 可选请求头

| 请求头 | 作用 |
|---|---|
| `X-TL-User: <id>` | 提交记录的用户,和遥测用户一样加盐哈希后存储。发送**和遥测 SDK 相同的用户 id**(TelemetryDeck SDK 需要显式设置用户),记录就能在管理界面和读取 API 里关联到这个用户的事件。它也保护这条记录:只有带相同 `X-TL-User` 的请求才能更新它。 |
| `X-TL-Session: <id>` | 会话 id,随记录保存。 |
| `X-TL-Test: 1` | 测试数据:和测试事件一样,只在选择「测试数据」时显示。debug 构建发送它。 |
| `Idempotency-Key: <id>` | 用于新建:24 小时内用同一个 key 重试,会返回第一次存下的记录,而不是再存一遍(比如和待发送内容一起保存的 UUID)。同一个 key 配上不同的请求体返回 `422 IDEMPOTENCY_KEY_REUSED`。更新和 upsert 本身就是幂等的。 |

这四个都是 TelemetryLite 自己的;不带它们的请求就是普通的 Airtable 请求。浏览器可以从任何来源发请求(CORS 允许 `GET`、`POST`、`PATCH`、`PUT` 和这些请求头)。

### 客户端示例

Swift:

```swift
var req = URLRequest(url: URL(string: "https://telemetry.example.com/v0/myapp/Feedback")!)
req.httpMethod = "POST"
req.setValue("Bearer tl_…", forHTTPHeaderField: "Authorization")
req.setValue("application/json", forHTTPHeaderField: "Content-Type")
req.setValue(userID, forHTTPHeaderField: "X-TL-User")          // 遥测用的用户 id(如果有)
req.httpBody = try JSONSerialization.data(withJSONObject: ["fields": ["Rating": rating, "Comment": text]])
let (_, response) = try await URLSession.shared.data(for: req)  // 200 = 已保存
```

Kotlin(OkHttp):

```kotlin
val body = JSONObject(mapOf("fields" to mapOf("Rating" to rating, "Comment" to text))).toString()
val req = Request.Builder().url("https://telemetry.example.com/v0/myapp/Feedback")
    .header("Authorization", "Bearer tl_…").header("X-TL-User", userId)
    .post(body.toRequestBody("application/json".toMediaType())).build()
client.newCall(req).execute().use { check(it.code == 200) }
```

浏览器:

```js
await fetch("https://telemetry.example.com/v0/myapp/Survey", {
  method: "POST",
  headers: { Authorization: "Bearer tl_…", "Content-Type": "application/json" },
  body: JSON.stringify({ records: answers.map(fields => ({ fields })), typecast: true }),
});
```

### 错误

错误沿用 Airtable 的格式 `{"error": {"type": "…", "message": "…"}}`,现有的错误处理继续有效。message 会说明怎么改。

| 状态码 | 类型 | 什么时候 |
|---|---|---|
| 401 | `AUTHENTICATION_REQUIRED` | 没有 key,或 key 不存在、已吊销 |
| 403 | `INVALID_PERMISSIONS_OR_MODEL_NOT_FOUND` | 用读取 key 写入、用写入 key 列出;更新时没带这条记录的 `X-TL-User` |
| 404 | `NOT_FOUND` | 表不存在(且自动建表已关闭,或表数已达上限);记录 id 不存在 |
| 405 | `METHOD_NOT_ALLOWED` | `DELETE`(不能通过 API 删除记录) |
| 413 | `INVALID_REQUEST_UNKNOWN` | 请求体超过 2 MB |
| 422 | `INVALID_VALUE_FOR_COLUMN`、`UNKNOWN_FIELD_NAME`、`INVALID_RECORDS`、`INVALID_REQUEST_UNKNOWN` | 值不符合字段要求、锁定的表收到未知字段、请求格式不对 |
| 422 | `RECORD_LIMIT_REACHED` | App 的记录配额已满(管理员可以调高) |
| 422 | `IDEMPOTENCY_KEY_REUSED` | `Idempotency-Key` 被用在了另一个请求上 |
| 429 | `RATE_LIMIT_REACHED` | 同一个客户端每分钟超过 120 条记录(`Retry-After` 给出等待时间) |
| 503 | `SERVER_BUSY` | 服务器繁忙(`Retry-After`),稍后重试 |

客户端只要在没收到 `200` 时保留记录并重试,就不会丢数据。

## 表和字段

### 自动建表与名称

- 第一次写入不存在的 `/{base}/{table}` 会自动建表(可以在 设置 → 记录 里关闭,关闭后不存在的表返回 `404`)。一个 App 最多 50 张表。
- 两个 base 里的同名表是两张表。如果客户端用两种写法访问同一张表(比如 Airtable 的 `tbl…` id 和表名),每种写法第一次都会各建一张表:在表格页把第二种写法加为这张表的另一个名称(管理 → 名称),或者把误建的两张表合并。

### 开放与锁定

新表是**开放**的:还不存在的字段会自动添加,类型按第一个值推断(文本;超过 1 KB 为长文本;数字;勾选框;字符串列表为多选),文本字段收到更长的文本时会变成长文本。字段确定之后,**锁定**这张表(表列表里的按钮):之后未知字段会被拒绝,防止通过公开的 key 写进垃圾数据。字段名 1 到 255 字节,不能含引号、反斜杠或控制字符。

### 字段类型

在「字段」页设置字段类型。规则对修改之后的写入生效,已存的值不会被改写。

| 类型 | 接受 | 带 `typecast` 时还接受 |
|---|---|---|
| `text` | 字符串,最长 1 KB(或字段设置的最大长度) | 数字或 `true`/`false`,存为文本 |
| `long_text` | 字符串,最长 10 KB | 同 `text` |
| `number` | 数字,可限定最小值和最大值 | 数字字符串 |
| `rating` | 字段范围内的整数(默认 1–5;0–10 时汇总里显示 NPS) | 数字字符串 |
| `checkbox` | `true` / `false` | `"true"`、`"false"`、`"1"`、`"0"`、数字 |
| `single_select` | 一个字符串;字段设了选项时必须是其中之一 | 数字,存为文本 |
| `multi_select` | 字符串列表(最多 100 个);字段设了选项时每个都必须是选项之一 | 逗号分隔的字符串 |
| `date` | `YYYY-MM-DD`(必须是真实存在的日期)或 RFC 3339 时间 | |
| `email` | 邮箱地址 | |
| `url` | `http://` 或 `https://` 网址 | |

字段可以设为**必填**(每条记录都必须有值)或**仅管理员**(客户端不能发送,由管理员在记录表格里填写,比如处理状态、标签、备注)。空值(`null`、`""`、`[]`、`false`)不保存。一条记录最多 50 个非空字段,一张表最多 100 个字段。

## key 与安全

- **写入 key** 会打包进 App 和网页,应当视为公开。它可以新建记录;只有指明记录 id(随机生成,只返回给创建它的客户端和读取 key)时才能更新这条记录,而对带 `X-TL-User` 发送的记录,还必须带上相同的 `X-TL-User`。它永远不能列出、读取或删除记录。
- **读取 key** 是私密的,给脚本和 AI agent 用。它可以列出记录(`GET /v0/…`)和使用[读取 API](READ_API.zh-CN.md),不能写入。
- 在设置里吊销 key 立即生效。
- IP 地址只用来确定国家和城市,从不存储;用户是加盐哈希。客户端放进字段的内容会原样保存,所以只在确实需要时才收集个人信息。

## 表格页

App →「表格」列出所有表:名称、字段、记录数、最近一条记录、App 的用量与配额,以及锁定按钮。打开一张表有四个标签:

- **记录**:最新的在前。可以按一个字段筛选(文本包含该值,数字或选项等于该值,勾选框勾选与否)。「用户」列点击后打开这个用户的事件。`admin_only` 字段可以直接在表格里编辑。
- **汇总**:按字段汇总:数字和评分显示均值和每周趋势,评分另有分布(0–10 时算 NPS);选项、勾选框和反复出现的短文本显示占比;其他文本显示最新的几条。点击占比会打开对应的记录。
- **字段**:类型、显示名称、选项、范围、最大长度、必填、仅管理员;添加或删除字段(删除会把这个字段的值从所有记录里移除)。
- **管理**:名称、把另一张表合并进来、保留期(删除超过 N 天的记录;0 表示永久保留)、删除表。

「导出 CSV」下载当前所选的数据(正式或测试),UTF-8 带 BOM,表格软件能正确显示中文;会被表格软件当公式执行的文本前面会加 `'`。设置 → 记录 里可以调整配额(记录数和 MB)和是否自动建表。

## 读取记录

- **Airtable 的列出接口**,用读取 key:`GET /v0/{base}/{table}`,参数 `pageSize`(最多 100)、`offset`(上一页返回的)、`fields[]`、`sort[0][field]` / `sort[0][direction]`。默认按创建时间从旧到新。`filterByFormula`、`view` 等其他参数会被拒绝并给出提示,不会被悄悄忽略。与读取 API 共用每个读取 key 每分钟 120 次的限额。
- **用于分析和 AI agent**:读取 API 在 `/r/v1/` 里列出所有表,按记录返回、每个字段一列(`/r/v1/records?table=…`,也可以输出 `md` 或 `csv`),并能做聚合(`/r/v1/query?table=…&metric=avg(fields.Rating)&interval=week`)。在 `/r/v1/events` 上用 `where=user:<用户>` 可以看到写这条记录的人做了什么。详见 [READ_API.zh-CN.md](READ_API.zh-CN.md)。

## 从 Airtable 迁移

1. 把 base URL 从 `https://api.airtable.com` 换成你的服务器,路径保持不变(`/v0/{base}/{table}`)。
2. 替换 Airtable 令牌:用来写入的换成写入 key,用来读取的换成读取 key。同一个令牌既写入又列出的客户端需要两个 key,各用在对应的请求上。
3. 如果客户端既用 `tbl…` id 又用表名访问同一张表,把第二种写法加为这张表的另一个名称。
4. 可选:设置字段类型并锁定表结构;发送 `X-TL-User`(upsert 必需),会重试的客户端发送 `Idempotency-Key`。

不用改就能用:新建(单条、批量、`typecast`)、列出(`pageSize`、`offset`、`fields[]`、`sort`)、按 id 更新(`PATCH` / `PUT`,单条或批量)。需要改:upsert(加上 `X-TL-User`)。不提供:删除记录、按 id 读取单条记录、用 `filterByFormula` 或 `view` 筛选列表(分页读取后在客户端筛选,或改用读取 API)、meta API、附件。

### 复制已有数据:`scripts/import_airtable.py`

```sh
AIRTABLE_TOKEN=pat… TL_ADMIN_PASSWORD=… python3 scripts/import_airtable.py \
  --server https://telemetry.example.com --app <app id> --base appXXXXXXXXXXXXXX --table Feedback
```

只需要 Python 3,以及对这个 base 有 `data.records:read` 权限的 Airtable 令牌。它读取整张表(或 `--view <视图名>`),写进 App 里相同的 `{base}/{table}`(`--to-base` / `--to-table` 可以换成别的),所以切换后客户端照常工作。记录保留原来的 `rec…` id(同一份数据再导入另一张表或另一个 App 时,改用由原 id 派生的 id)和 `createdTime`,因此**再次运行只会补上新增的记录**:可以先导入、再切换客户端、然后再导入一次,补上中间新来的记录。Airtable 以对象返回的值会转成文本(附件取 URL,协作者取姓名或邮箱);字符串列表保持为列表。导入计入配额,可以写 `admin_only` 字段。App id 在管理界面的地址栏里(`#/app/<id>/…`)。

## 限制

| 限制 | 数值 |
|---|---|
| 每个请求的记录数 | 100(Airtable 是 10) |
| 请求体 | 2 MB,gzip 解压后 8 MB |
| 写入频率 | 每个写入 key + IP 每分钟 120 条记录 |
| 读取频率(`GET /v0`、`/r/v1`) | 每个读取 key 每分钟 120 次 |
| 每个 App 的表数 | 50 |
| 每张表的字段数 / 每条记录的非空字段数 | 100 / 50 |
| 文本 / 长文本 | 每个值 1 KB / 10 KB |
| 多选值的选项数 | 100 |
| 每个 App 的配额(默认,可在设置里调整) | 100,000 条记录、200 MB |
| `Idempotency-Key` 记忆时长 | 24 小时 |
