# 接口契约

本文件是 `zhibang-bridge` 对外承诺的稳定契约。主系统（`erp-sales-ordering`）只依赖这里的字段与语义；
下游实现细节（智邦页面结构、登录编码）变化时，由本进程内部消化，不改这里。

- 基地址：`http://127.0.0.1:8099`（默认只监听回环，见 [OPERATIONS.md](OPERATIONS.md)）
- 传输：HTTP/1.1，请求与响应均为 `application/json; charset=utf-8`（转发与 `/v1/raw` 除外）
- 金额：**一律整数分或万分之一元整数**，不使用浮点累加

## 1. 通用约定

### 1.1 响应信封

成功：

```json
{ "ok": true, "...": "..." }
```

失败：

```json
{
  "ok": false,
  "error": {
    "code": "upstream_error",
    "message": "智邦返回登录页（HTTP 200）",
    "hint": null
  }
}
```

`code` 是稳定枚举，调用方按它分支；`message` 是给人看的中文，可能随版本调整；`hint` 是可选的操作建议。

### 1.2 错误码

| code | HTTP | 含义 | 调用方建议 |
| --- | --- | --- | --- |
| `bad_request` | 400 | 参数缺失或格式错误（含请求体不是合法 JSON、未知键、`Content-Type` 不支持等提取失败） | 修正参数，不要重试 |
| `unauthorized` | 401 | 缺少/错误的 Bearer Token | 检查 `ZB_ACCESS_TOKEN` 配置 |
| `not_found` | 404 | 镜像里没有该方案，或客户收货地址/合同不存在 | 取价改用"按客户+商品+单位取价"；收货地址检查 `address_id`/`ord`，不要按 Id 猜 |
| `field_not_found` | 404 | 字段在合同添加页不存在，或存在但没有 `source.options`（不是下拉） | 检查 `dbname`；不要按字段名猜下拉值 |
| `upstream_error` | 502 | 智邦不可达、返回登录页、返回非 JSON | 可重试 1 次；持续失败查 [OPERATIONS.md](OPERATIONS.md#排障) |
| `config_error` | 500 | 网关配置缺失或功能关闭 | 按 `hint` 补齐配置。正式合同地址读写保持关闭 |
| `invalid` | 422 | 格式合法但语义无效（如路径/请求里的 `ord`、`customer_id` 为 0，地址/版本格式非法，来源地址全空） | 修正参数后由用户重新选择，不要重试写入 |
| `address_changed` | 409 | 写前重读来源地址发现版本变化（含同 ID 修改任一收件字段） | 重新拉取地址列表并让用户重新选择，禁止自动刷新覆盖 |
| `address_conflict` | 409 | 目标合同已有不同/部分/仅备注人工收货信息，或读后出现人工修改 | 不覆盖；先 GET 核对，由人工决定 |
| `customer_mismatch` | 409 | 合同归属客户（合同页关联客户/主客户）与请求 `customer_id` 不一致 | 核对合同与请求客户，禁止写入 |
| `state_conflict` | 409 | 合同不可编辑、多行空白行、列不可安全保存、同一合同已有写入执行中等写前状态冲突 | 未提交写入（并发冲突的等待方不得额外调用上游）；转人工处理，不自动反审/重审 |
| `upstream_rejected` | 409 | 保存请求**已提交**后上游明确拒绝（`PopMessage` 文案脱敏） | 不能视为零提交；先 GET 对账，不要自动重发 |
| `upstream_duplicate` | 409 | 保存请求**已提交**后上游提示重复提交，目标快照未确认 | 先 GET 对账，不要自动重发 |
| `readback_mismatch` | 502 | 上游保存响应成功，但回读与目标快照不符 | 先 GET 对账，不要自动重发 |
| `upstream_uncertain` | 502 | 保存请求**已提交**后连接异常/临时错误/无法识别响应且回读未确认 | 结果未知；先 GET 对账，禁止自动重发 |
| `upstream_timeout` | 504 | 保存请求**已提交**超时且单次回读未确认目标快照 | 结果未知；先 GET 对账，禁止自动重发 |

### 1.3 鉴权

设置 `ZB_ACCESS_TOKEN` 后，除 `GET /healthz` 外所有接口都要求：

```
Authorization: Bearer <token>
```

未设置时不校验，只应配合 `ZB_BIND=127.0.0.1:...` 使用。网关**不**把调用方的凭据透传给智邦：
智邦侧的账号密码只存在于网关进程环境里。

### 1.4 缓存标记

转发类接口会带响应头：

| 头 | 值 | 含义 |
| --- | --- | --- |
| `x-bridge-cache` | `hit` | 命中网关本地 TTL 缓存，未访问智邦 |
| `x-bridge-cache` | `miss` | 访问了智邦（或该请求不可缓存） |
| `x-bridge-identity` | `gateway` | 请求用的是网关自己维护的智邦账号 |
| `x-bridge-identity` | `caller` | 请求沿用了调用方自带的智邦身份（token 或 session） |

缓存只作用于 **GET + `ZB_FORWARD_CACHE_PATHS` 前缀命中 + 未自带身份** 的 OpenAPI 转发；移动端 POST 不缓存。

### 1.5 身份：沿用调用方，还是用网关账号

| 调用方 | 网关行为 | `x-bridge-identity` |
| --- | --- | --- |
| 不带身份 | 用网关账号登录并注入 | `gateway` |
| 带 `ZBAPI-Token` 头（OpenAPI） | 原样使用，只发一次 | `caller` |
| body 里带非空 `session`（移动端） | 原样使用，只发一次 | `caller` |
| 自带身份被智邦拒绝 | 原样返回错误，**不**替换成网关身份 | `caller` |
| 不带身份，且网关没配 OpenAPI 账号 | 不访问智邦，直接返回 `500 config_error`，`hint` 说明怎么补配置 | — |

沿用调用方身份的目的是保住智邦侧的审计归属：谁开的单就是谁。网关不会在调用方身份失效时
偷偷换成自己的账号，因为那会让智邦合同显示成"网关账号开的单"。调用方要自己处理重登。

---

## 2. 健康与会话

### GET /healthz

一次性拿到进程、会话、镜像、缓存状态，供监控和排障使用。**不需要 Bearer**：即使设置了
`ZB_ACCESS_TOKEN`，健康检查也始终可访问（只允许 `/healthz` 这一个精确路径，`/healthz/`、
`/healthzfoo` 等未注册路径仍按鉴权规则处理）。

```bash
curl -s localhost:8099/healthz | jq
```

```json
{
  "ok": true,
  "service": "zhibang-bridge",
  "version": "0.1.0",
  "uptime_s": 18,
  "base_url": "http://192.168.2.49:2022",
  "session": {
    "phase": "logged_in",
    "account": "邓伊***",
    "logged_in_at": "2026-12-03T10:51:00.517502Z",
    "login_count": 1,
    "relogin_count": 0,
    "last_login_ms": 357,
    "last_error": null
  },
  "price_schemes": {
    "count": 5,
    "refreshed_at": "2026-12-03T10:51:01.105672Z",
    "last_error": null
  },
  "contract_save": { "configured": true },
  "forward_cache": { "enabled": false, "ttl_s": 0, "hits": 0, "misses": 0, "entries": 0 },
  "features": {
    "shipping_addresses": {
      "contract_version": "shipping-addresses/v1",
      "simulator": false,
      "read_enabled": false,
      "write_enabled": false
    }
  }
}
```

`features.shipping_addresses` 是纯新增能力探测字段：

| 字段 | 语义 |
| --- | --- |
| `contract_version` | 收货地址能力契约版本，当前固定为 `shipping-addresses/v1`；后续只增字段不改语义 |
| `simulator` | 仅在隔离回环联调二进制（`--features shipping-simulator` 构建 + `--shipping-simulator` 启动且 `ZB_BASE_URL` 为回环地址）中为 `true`；默认/生产构建与真实进程恒为 `false` |
| `read_enabled` | 表示客户列表已配置。普通构建需启用读取开关并配置 Bearer。合同地址读取另看 `shipping.read` |
| `write_enabled` | 仅测试专用离线模拟器同时打开读取与写入开关时为 `true`；真实进程恒为 `false`，即使设置 `ZB_SHIPPING_ADDRESS_WRITE_ENABLED=1` 也不会变成 `true` |

能力探测以 `healthz.features.shipping_addresses` 为准，调用方需区分三种不可用形态：

- **普通构建**按配置分别报告列表和合同读取，写入始终关闭。
- **隔离回环模拟器**：`contract_version="shipping-addresses/v1"`、`simulator=true`，且按环境开关得到 `read_enabled/write_enabled`；仅能连接本机回环 mock，不能指向真实智邦。
- **旧版网关（未包含本能力）**：`/healthz` 没有 `features` 字段，三条收货地址路由返回 `404` 且响应体为空（不是 `500 config_error`）。调用方必须把缺 `features`、`404` 空体与 `500 config_error` 都视为能力不可用并降级，不要把能力不可用当作「没有地址」，也不要反复调用新接口。

不要把 `simulator=true` 的联调结果当成真实智邦证据；真实进程的读取/写入边界见下文与
[SHIPPING-ADDRESSES.md](SHIPPING-ADDRESSES.md)。

`session.phase` 取值：

| phase | 含义 |
| --- | --- |
| `logged_out` | 还没登录过（进程刚启动） |
| `logged_in` | 有可用 Cookie |
| `expired` | 收到登录页/失效响应，已作废，下次调用会重登 |
| `failed` | 登录失败，`last_error` 有原因（账号错、被锁定、网络不通） |

### GET /v1/session

只返回会话部分：

```json
{ "ok": true, "session": { "phase": "logged_in", "account": "邓伊***", "login_count": 1 } }
```

### POST /v1/session/login

强制丢弃现有 Cookie 并立即重新登录，用于"改了密码/换账号/怀疑会话异常"后的即时生效（不必重启进程）。

```bash
curl -s -X POST localhost:8099/v1/session/login | jq
```

返回同 `GET /v1/session`。登录失败返回 502 + `upstream_error`，`session.last_error` 保留原因。

---

## 3. 价格方案（逆向接口，本地实现）

价格方案是智邦销售单据内部的对象，OpenAPI 没有对应端点；本进程用 Web 会话读取方案详情页，
解析成结构化数据落到本地镜像，再对外提供查询。**镜像不是实时价**：默认每 30 分钟刷新一次，
`refreshed_at` 就是这批价格的采样时间。

### GET /v1/price-schemes

列出镜像里的所有方案（不含商品行，避免响应过大）。

```bash
curl -s localhost:8099/v1/price-schemes | jq
```

```json
{
  "ok": true,
  "refreshed_at": "2026-12-03T10:51:01.105672Z",
  "count": 5,
  "schemes": [
    {
      "id": 7,
      "title": "杭州三新冷冻姜建军",
      "is_tax": true,
      "customers": [
        { "customer_id": 4787, "customer_name": "杭州三新冷冻姜建军", "customer_code": "KH001" }
      ],
      "items_count": 2,
      "effect_from": "2026-12-03 13:14:49",
      "effect_to": "2027-12-31 13:58:54",
      "order_index": 1,
      "refreshed_at": "2026-12-03T10:51:01.105672Z"
    }
  ]
}
```

`effect_from`/`effect_to` 是**智邦本地时间（+08:00）字符串**，不是 RFC3339；`refreshed_at` 是 UTC。

### GET /v1/price-schemes/{id}

单个方案详情，含客户表与商品行（含单位）。`id` 是智邦方案 Id（数字）。

```bash
curl -s localhost:8099/v1/price-schemes/7 | jq
```

```json
{
  "ok": true,
  "scheme": {
    "id": 7,
    "title": "杭州三新冷冻姜建军",
    "is_tax": true,
    "customer_dimension": 2,
    "ladder_price": false,
    "order_index": 1,
    "creator": "超级管理员",
    "created_at": "2026-12-03 13:59:05",
    "remark": "",
    "effect_time": "2026-12-03 13:14:49至2027-12-31 13:58:54",
    "effect_from": "2026-12-03 13:14:49",
    "effect_to": "2027-12-31 13:58:54",
    "fetched_at": "2026-12-03T10:51:01.105672Z",
    "customers": [
      { "customer_id": 4787, "customer_name": "杭州三新冷冻姜建军", "customer_code": "KH001", "contact": "姜建军" }
    ],
    "items": [
      {
        "product_id": 2139,
        "product_name": "原点荞麦窝窝头235g*20包",
        "product_code": "3.01.001.0003",
        "product_model": "235g*20包",
        "unit_id": 368,
        "unit_name": "件",
        "units": [
          { "unit_id": 368, "unit_name": "件" },
          { "unit_id": 369, "unit_name": "包" }
        ],
        "price": "53",
        "sale_price": "53",
        "suggested_price": "53",
        "purchase_price": "0",
        "remark": "10送2"
      }
    ]
  }
}
```

字段语义：

| 字段 | 说明 |
| --- | --- |
| `title` | 方案主题（智邦里就是客户名的情况很常见） |
| `customer_dimension` | 客户维度原始枚举值，镜像不改写 |
| `ladder_price` | 是否启用阶梯价；启用时本进程**不**做阶梯计算，只保留原始数据 |
| `order_index` | 方案重要指数，取价时数值大的优先 |
| `items[].unit_id` | 该行价格绑定的单位 Id；同一商品不同单位是不同行 |
| `items[].price` | 实际取用价：销售单价非空用它，否则用建议售价；十进制字符串原样透传 |
| `items[].units` | 商品可选单位（来自方案页单位列的下拉选项），用于前端选择单位 |
| `items[].remark` | 方案行备注，如「10送2」 |
| `effect_time` | 有效期原文（智邦本地时间），形如 `2026-12-03 13:14:49至2027-12-31 13:58:54`；空串表示不限 |
| `effect_from`/`effect_to` | `effect_time` 按「至」拆出的起止时间；单边为空表示该侧不限。页面上的 `EffectTime` 缺失或格式不合法时，整次刷新失败而不是猜默认值 |

### GET /v1/price-schemes/lookup

按「客户 + 商品 + 单位」取价，主系统开单时调用这个。

| 参数 | 必填 | 说明 |
| --- | --- | --- |
| `customer_id` | 是 | 智邦客户 Id（与 billlist 的 `company` 同体系） |
| `product_id` | 是 | 智邦商品 Id（与 billlist 的 `ord` 同体系） |
| `unit_id` | 否 | 智邦单位 Id；省略或 0 表示不限单位，命中后返回该行实际单位 |

```bash
curl -s 'localhost:8099/v1/price-schemes/lookup?customer_id=4787&product_id=2139&unit_id=368' | jq
```

```json
{
  "ok": true,
  "lookup": {
    "found": true,
    "customer_id": 4787,
    "product_id": 2139,
    "unit_id": 368,
    "unit_name": "件",
    "price": "53",
    "price_e4": 530000,
    "scheme_id": 7,
    "scheme_title": "杭州三新冷冻姜建军",
    "effect_from": "2026-12-03 13:14:49",
    "effect_to": "2027-12-31 13:58:54",
    "effective_now": true,
    "source": "scheme",
    "refreshed_at": "2026-12-03T10:51:01.105672Z"
  }
}
```

未命中（该客户没有这个商品的方案价）：

```json
{
  "ok": true,
  "lookup": {
    "found": false, "customer_id": 4787, "product_id": 2139, "unit_id": 369,
    "price": null, "price_e4": null, "scheme_id": null, "effective_now": false,
    "source": "scheme", "refreshed_at": "2026-12-03T10:51:01.105672Z"
  }
}
```

**取价规则**（实现见 `src/schemes.rs` 的 `Mirror::lookup`）：

默认镜像刷新先从客户价格策略列表读取全部策略 Id，再逐个读取详情。noload 页面先执行 ReportCallBack 初始化，使用返回的首屏和分页元数据继续翻页；非 noload 页面先用壳参数请求第一页，再接管首次列表回调元数据。页面壳可为 pagesize=100，实际回调可为 10。2026-12-28 受控只读观察为 336 条、34 页、末页 6 行，所有翻页请求 endpos=9（始终为 pagesize - 1）。列表按 headers[].dbname == "ID" 读取主键，并校验跨页 recordcount/pagecount/pagesize 一致、连续页码、页数与行数一致、ID 唯一及最终总数。单次最多读取 50 页，失败时保留旧镜像。

设置 ZB_SCHEME_IDS 时跳过列表分页，仅刷新配置的 Id。ZB_SCHEME_SCAN_MAX_ID 作为旧配置兼容项保留，默认分页路径不读取它。以上分页处理保持接口响应结构和客户、商品、单位匹配规则。

1. 只考虑客户表里包含该 `customer_id` 的方案；
2. 商品 Id 必须相等；`unit_id` 非 0 时单位 Id 必须相等（不做单位换算）；
3. 排序键 =（是否在有效期内, 方案重要指数），**有效期内的方案优先**，其次重要指数大的优先；
4. `effective_now=false` 表示命中的方案已过期或未生效——调用方应自行决定是拒绝还是回退到商品档案价；
5. 有效期形如 `YYYY-MM-DD HH:MM:SS`（智邦本地时间，固定 +08:00）；起止都为空表示不限，只填一侧表示单边不限。**畸形有效期不会当成"不限"**：解析失败会让整次刷新失败（见「POST /v1/price-schemes/refresh」），已落盘的畸形值在取价时一律按"不在有效期内"处理。
6. **已知限制**：取价只按「客户表里包含该 `customer_id`」匹配，**不看** `customer_dimension`（维度字段只原样透传，不参与过滤）。因此非 `== 2` 维度（全客户、按客户分类等）的方案**只要客户表里有这个客户也会命中**；这类方案的客户表在真实页面上是什么形态尚未真机验证（见 [REVERSE-ENGINEERING.md](REVERSE-ENGINEERING.md#8-升级后回归清单)）。调用方若发现命中来源与预期不符，可用返回的 `scheme_id` 反查方案详情。

`price_e4` 是万分之一元整数（`"53"` → `530000`），给需要整数运算的调用方；字符串解析失败时为 `null`。

### POST /v1/price-schemes/refresh

立即同步一次镜像（不等定时器）。同步是**全有或全无**的：每个由列表分页或 `ZB_SCHEME_IDS` 指定、页面正常的 Id
（返回页面过小 / 没有 `PageInitParams` 的记 `skipped`，不算失败）都必须抓取并解析成功，
且至少解析出一个方案，才整体替换镜像；任一抓取/解析失败（`failures > 0`）或 `parsed == 0`
就整次失败、保留旧镜像、不前进 `refreshed_at`，返回 `502 upstream_error`。

```bash
curl -s -X POST localhost:8099/v1/price-schemes/refresh | jq
```

```json
{
  "ok": true,
  "sync": {
    "reason": "manual",
    "scanned": 5,
    "parsed": 5,
    "schemes": 5,
    "skipped": 0,
    "failures": 0,
    "duration_ms": 946,
    "refreshed_at": "2026-12-03T10:51:01.105672Z"
  }
}
```

失败时（部分方案解析失败，或页面结构变化导致一个都没解析出来）：

```json
{
  "ok": false,
  "error": {
    "code": "upstream_error",
    "message": "本次刷新有 1 个方案抓取或解析失败（扫描 5，成功 4，跳过 0），保留旧镜像；失败样例：3: 方案 3 缺少 EffectTime 字段，页面结构可能已变化",
    "hint": null
  }
}
```

| 字段 | 说明 |
| --- | --- |
| `reason` | `startup` / `interval` / `manual` |
| `scanned` | 实际请求过的方案 Id 数（列表分页结果或 `ZB_SCHEME_IDS`） |
| `parsed` | **本次**成功解析的方案数，不是镜像总数 |
| `schemes` | 替换后镜像里的方案总数（成功时等于 `parsed`） |
| `skipped` | 返回页面过小/没有 `PageInitParams` 的 Id（多数是已删除的 Id） |
| `failures` | 请求失败或解析失败的 Id 数；>0 时整次失败，不替换镜像 |
| `duration_ms` | 本次抓取 + 解析耗时 |
| `refreshed_at` | 只在成功替换镜像时前进；失败时保留旧值 |

失败时 `parsed=0` 或 `failures>0` 都不会用残缺数据覆盖旧镜像；错误文案带计数与失败样例，
排障见 [OPERATIONS.md](OPERATIONS.md#排障)。

### POST /v1/contracts/{ord}/completion-submissions

仅回环模拟支持 `completion-submission/v1`。除下方明细提交开关外，还要求合同读取、客户地址列表和模拟设址能力全部可用。先核对 `/v1/contracts/capabilities` 的 `completion.submission_schema`。`completion.write_guard` 和 `detail.write_guard` 保持 `none`。生产关闭。POST 和 GET 均需唯一 Bearer，响应 `Cache-Control: no-store`。

```json
{"request_id":"61b10ac5-0279-46ef-93f0-f48faf8d4494","customer_id":7,"expected_number":"DEMO","expected_contract_version":"r1","expected_non_address_digest":"bill1_示意","rows":[{"row_id":64,"business_type":"正常","fields":{"sysIcusIInheritIdIidI4023":"模拟物流"},"expected_fields":{"sysIcusIInheritIdIidI4102":"","sysIcusIInheritIdIidI4023":""}}],"shipping_selection":{"address_id":"sa_示意","expected_address_version":"v1_示意"}}
```

冻结同一份 `shipping-observation` 的 `contract_version`、`non_address_digest` 和经详情核实的行原值。`rows` 非空，`business_type` 对应 4102，`fields` 只接受完整字段名的 4023、4089、4090、4091。`expected_fields` 用完整字段名逐项给出字符串原值，键集合必须与更新目标相同。缺列与空字符串有别。仅支持空址且修改页可编辑的合同。省略 `shipping_selection` 时保留空址。提供时从同客列表冻结地址键及版本。按原值、行集合与版本校验，一张表单单发。请求摘要沿用下方算法，首行改为 `completion-submission/v1`。

请求 `row_id` 始终为正整数。上游详情 `Id` 可为正整数或等值规范十进制字符串，拒绝前导零、符号、空白、浮点数、超出有符号 64 位范围及转换后重复。缺失原值不可用空串代替。仅对 Web 模型 4091 的整数零允许与详情字符串 `"0"` 对照。

保存前逐字核对备注，以及两侧都返回的审批状态、当前审批人。按行键核对全部行及其列，包括未请求的行和非目标列。即使合同版本相同，任一不符也返回 `409 state_conflict`，不发送保存。

### GET /v1/contracts/{ord}/completion-submissions/{request_id}

仅查本地记录，404 不能证明未发。与明细提交共用合同锁、请求键及未决阻断。旧接口入参不变，禁止降级重发。响应沿用明细提交报告，并有 `contract_version`、`approval_status`、`approver_present`，未核实时为 null。只有 200 `confirmed` 可继续。免审流程返回 `approval_required=false`，审批字段由独立详情读取。旧账本仍可返回 `approval_pending`。意外转待审批、断开或回读异常返回 202 `pending`。所有 202 均停写，仅查证，不换键、不重发。

### POST /v1/contracts/{ord}/detail-submissions

隔离协议 `detail-submission/v1`。仅在 `shipping-simulator` 构建加 `--shipping-simulator`、本机回环、`ZB_DETAIL_SUBMISSIONS_ENABLED=1`、配置保存和 OpenAPI 身份时可用。正式环境关闭。POST 与下述 GET 都必须配置并提供唯一 Bearer，所有响应 `Cache-Control: no-store`。先核对 `/v1/contracts/capabilities` 中 `detail.submission_schema` 与此协议一致。`detail.write_guard` 仍为 `none`，没有原子版本保护。旧 `detail-fields` 不接受 `request_id`，不得用于降级重发。

```json
{"request_id":"61b10ac5-0279-46ef-93f0-f48faf8d4494","business_type":"正常","rows":[{"row_id":64,"fields":{"sysIcusIInheritIdIidI4023":"模拟物流"}}]}
```

`application/json`，请求键为小写 UUIDv4。`rows` 非空，正整数行号唯一，行级业务类型可覆盖可选默认值。仅允许自定义明细列 `sysIcusIInheritIdIidI` 加数字，4102 用 `business_type`。重复 JSON 键、跳过列、未校验下拉、空操作均拒绝。首次发送前冻结完整 UTF-8 请求字节。`request_digest` 是 `SHA256(b"detail-submission/v1\n" + ascii(ord) + b"\n" + 原始请求字节)` 的 64 位小写十六进制，ord 为规范十进制。含请求键，不重排或补换行。

返回直接 JSON 对象，含 `schema`、`tenant`（`loopback`）、`ord`、`request_id`、`request_digest`、`ok`、`state` 和下列证据。HTTP 200 `confirmed` 要求 `upstream_report="saved"` 且独立详情核对成功。HTTP 202 `pending` 返回 `ok=false`，禁止接续写入。

- `attempted` 为 `true` 表示调用过单发保存，发送阶段中断且无法确定时为 `null`。`upstream_report` 为 `saved` 或 `unknown`。
- `readback_matches` 为 `true`、`false` 或 `null`（无可靠回读）。`independently_verified` 仅表示独立详情的合同、客户、请求行和指定字段匹配。即使匹配，也不能单凭回读认领超时提交。
- `actual_save_count` 恒为 `null`，`retry_allowed` 恒为 `false`。调用方关闭 POST 重试及跳转，超时、断开或异常只查证。

### GET /v1/contracts/{ord}/detail-submissions/{request_id}

请求键和合同锁统一使用上游 origin，等价 URL 写法不能重新占键。修改页行键必须为唯一规范正整数，重复或歧义时不提交。独立详情要求 `Id` 为唯一正整数且无大小写或空白别名，全部行键集合与修改页相同才可确认。

占键文件现为 `claim-v2`，内容带版本、规范来源、账套、请求键及摘要。升级前必须停止旧版本写进程；不支持新旧写进程混跑。首次新占键在目录级互斥锁内只做一次旧格式兼容检测，结果持久化到 `claim-compat-v2`。旧 `.claim` 的 URL 摘要不可逆，不枚举 URL 变体：仅其内容摘要能对应完整、校验通过的旧历史时接受兼容，并保留旧请求键的拒用记录；孤立占键、旧历史损坏或兼容记录损坏时拒绝所有新提交，返回 409，仅允许查询已有可信历史。404 仍不证明未提交。不得删除兼容记录或换目录绕过。

新格式占键后即使页面校验失败也只占用该来源和请求键，其他合同的新键仍可提交，不会因新版本正常失败触发旧格式全目录拦截。兼容检查不能识别旧文件属于哪个来源，因此旧孤立占键会保守影响该共享状态目录全部新明细提交；需人工核实，不能自动核销。

只读本地已持久化证据，200/202 与 POST 同结构。404 `not_found` 不证明未发送。409 `state_conflict` 包括并发占用、同键异体、跨合同复用、未决换键、记录损坏。同键同体已有记录只读返回。抢占成功后即使修改页校验失败，键也不可复用。相同来源、账套与 `ZB_STATE_DIR` 下跨重启不自动过期。不得删除、回滚或切换目录解除未决。

### POST /v1/contracts/{ord}/detail-fields

经老版 WebForms「合同修改」页补写合同**明细自定义字段**。常用值是业务类型
（`sysIcusIInheritIdIidI4102`，下拉值：正常/赠送/样品/促销/客情关系/补损/市场活动/展会样品），
也可以按页面 `dbname` 补写其它可保存列（如返利、运费、运费支付方式）。

为什么需要它：智邦 OpenAPI 的 `/webapi/v3/sale/contract/add` 对明细自定义字段**静默忽略**
（返回 200 但详情不回写，UI 元数据里这些字段 `canimport=false`）；唯一可行通道是模拟浏览器保存
`/SYSN/view/sales/contract/contract.ashx?view=Modify`。网关会：GET 修改页取最新
`__billsavetimestamp` 与页面模型 → 重建全部表头与明细表单参数（含 `b_f_sv_contractlist`
控制字符表格）→ POST 保存 → 校验响应。读取修改页最多两次，保存只提交一次。若智邦要求选择审批人、返回重复提交或保存结果未知，先查详情，禁止自动重发。

明细和地址共用修改页审批检查。审批字段可省略。已提供的 `SpStatus` 允许“无需审批”“未审核”“审批通过”“通过”，已提供的 `CurSp` 要求空字符串。遇到待审批、重复字段、当前审批人有值或显式 JSON null 时，保存前返回 `409 state_conflict`。该规则只检查修改页，详情响应中的 `CurSp` 可为 null。


请求：

```json
{
  "business_type": "正常",
  "rows": [
    { "row_id": 64, "business_type": "正常" },
    { "row_id": 65 }
  ]
}
```

- `rows[].row_id` 必填，是合同详情 `contractlist[].Id`，不是商品 Id；未知键名（例如把
  `row_id` 拼成 `rowId`）会返回 `bad_request`，不会被静默忽略。
- `rows[].fields` 可选，键是页面里的明细列 `dbname`（如 `sysIcusIInheritIdIidI4092`），
  值是文本。**只有修改页表头里带 `source.options` 的列**才按下拉白名单校验：值会先去掉
  首尾空白，必须命中选项，否则返回 `bad_request` 并列出该列的可选值。选项里的空字符串
  `""` 也是合法值（升级后 4088 等明细下拉的首项就是空选项），用于清空该列，例如
  `{"fields":{"sysIcusIInheritIdIidI4088":""}}`。没有 `source.options` 的列（数量、金额等）
  按原文本**原样透传**，不做 trim 或格式转换。不在可保存列里的键会跳过并写进响应的
  `report.notes`。
- 业务类型 `sysIcusIInheritIdIidI4102` 不要放进 `fields`，请用 `business_type`；放进去会返回
  `bad_request`，避免业务类型列被静默覆盖。
- `business_type` 可选：`rows[]` 内的值优先；**省略**行级 `business_type` 时才取顶层默认值。
  行级显式 `""` 或纯空白表示保持页面原值，且优先于顶层默认值（不会回落到顶层）。首尾空白
  会先去掉再保存。
- 修改页没有可保存的业务类型列（表头缺失或 `cansave=false`）时，带非空 `business_type`
  返回 `bad_request`（文案统一是「没有业务类型列」，排障时不要据此断言页面完全没有该字段）；
  不带则跳过校验，并在 `report.notes` 写明「没有业务类型列」。表头存在但
  `source.options` 全空（页面配置缺失）时，带非空 `business_type` 会按原文本透传，并
  `tracing::warn!` + 在 `report.notes` 写「未找到 4102 options，已跳过校验」；不带则不提示。
- 物流公司列 `4023`（`sysIcusIInheritIdIidI4023`）是 **textbox 列**（没有下拉选项），
  传名称字符串即可，值来自 [`GET /v1/logistics-companies`](#get-v1logistics-companies)；
  整单同值不是服务端自动展开的，**每一行都要传**。如果该列被跳过但整单保存成功，
  网关会按固定 target `contract_logistics_skip` 写一条 `reason` 枚举警告日志：多行只记一条，
  重试只记最终成功的那次。原因码包括 `MissingKey`、`MissingKeyNameUnknown`、
  `MissingKeySameTitleCandidate`、`MissingKeyAmbiguousTitle`、`DuplicateKey`、`CansaveFalse`、
  `CansaveMissing`、`CansaveNull`、`CansaveTypeMismatch` 和防御性的 `UnexpectedFiltered`。
  日志不包含业务值、行 Id、原始候选键名或表头原文；响应中的 `report.notes` 保持原样。

响应：

```json
{
  "ok": true,
  "report": {
    "ord": 48,
    "saved": true,
    "attempts": 1,
    "rows": [
      { "row_id": 64, "business_type": "正常", "previous": "" },
      { "row_id": 65, "business_type": "正常", "previous": "赠送" }
    ]
  }
}
```

| 错误码 | 场景 |
| --- | --- |
| `config_error` | 未配置 `ZB_SAVE_USER` / `ZB_SAVE_PASSWORD`，或该账号没有合同修改权限（页面 `uistate` 不是 `modify`） |
| `bad_request` | `ord`/行 Id 非法、行 Id 在合同里不存在、未知请求键、`fields` 里出现 4102、`business_type` 或带 options 的 `fields` 列不在页面下拉选项里 |
| `upstream_error` | 修改页打不开、保存被智邦拒绝、保存结果待核实 |

`report.rows[].previous` 是**保存前**页面上的值，`business_type` 是本次实际写入后的值。行级与
顶层都省略（或显式空串）时是「保留原值」，此时 `business_type` 与 `previous` 相同，不能用
`previous` 判断这次是否真的改过；要判断变更请比较 `previous` 与请求值。

注意：写入者审计是 `ZB_SAVE_USER` 这个 UI 账号，不是调用方的 OpenAPI 身份；主系统应在
合同新增并回查成功后再调用本接口，失败时保留告警、提示人工在智邦合同详情补填。

### GET /v1/contracts/capabilities

要求配置并提交 Bearer，未授权 401。返回 `Cache-Control: no-store` 的直接 JSON 对象，`schema=contract-capabilities/v1`，进程启动实例 UUID、字符串 revision `1`、动态有效期 300 秒。仅显式隔离构建的模拟器声明 `environment=simulator`、`issuer=shipping-loopback`、`tenant=loopback`、`proof_ref=loopback/receipt/v1`、`create.mode=receipt_ord`。受控启动器首行提供 bridge、token、instance，须核实同源、实例及上述各项。正式 `create.mode=none`。`detail.write_guard=none`。仅隔离模拟器启用写入时声明 `shipping.write_guard=atomic_version` 和 `shipping.proof_ref=loopback/shipping/atomic/v1`，其他情况为 `none` 和空串。建单前重验，失效、漂移、缺证即停止。只认本次同步原生回执，不重发、不按号补认。`approval.required=false` 表示免审流程，历史状态仅供核对。

### POST /v1/contracts/{ord}/shipping-observation

首次读取与带基线核对均先校验原生详情信封。仅接受 `Code` 为整数 200、`Data` 为对象、可选 `Msg` 为明确允许的成功文本或空字符串。重复键、额外状态或别名、异常消息均拒绝，不生成摘要或匹配结论。

独立 OpenAPI 只读核对。`ZB_SHIPPING_OBSERVATION_ENABLED=1` 单独启用，默认关闭时返回 `500 config_error`。必须配置 `ZB_ACCESS_TOKEN` 并提供匹配的 Bearer，否则返回 401。所有响应带 `Cache-Control: no-store`。使用调用方 `ZBAPI-Token` 或配置的网关 OpenAPI 身份。仅请求 `POST /webapi/v3/sales/contract/detail`，请求体只含整数 `ord`，不使用 Web 修改会话或缓存，不创建、审批、补写或核销待对账记录。详情任意层重复键返回 502，摘要保留高精度小数差异。

```json
{"expected_number":"SAMPLE-A"}
```

必须提供精确合同编号。复查可附带首次响应的 `expected_non_address_digest`（值取 `non_address_digest`）。不接受审批人、地址或其他未声明参数。HTTP 200 的 `ok` 只表示读取及解析完成。调用方按以下字段判断结果。

| 字段 | 含义 |
| --- | --- |
| `requested_ord`、`number` | 请求主键及与详情 `Htid` 完全匹配的编号 |
| `reported_ord`、`reported_customer_id` | 仅取详情显式整数 `ord`、`CompanyId`，缺失为 `null`。不以请求值、客户名或移动列表显示值回填 |
| `ownership_verified`、`write_allowed` | 恒为 `false`，此接口不能证明本次创建归属，不能授权写入 |
| `shipping_address` | `[]` 返回 `null`。唯一非空对象行返回字符串 `source_key/area_key/recipient/mobile/phone/address/postal_code/delivery_remark`，保留原值及前导零。来源行键不是 PUT 的 `sa_` 标识 |
| `approval_status`、`current_approver` | `SpStatus` 和 `CurSp`。字段省略或 null 时返回 null。若意外进入待审批，停止写入并核对 |
| `non_address_digest`、`non_address_matches` | `bill1_` 加 SHA-256 的无填充 URL 安全 Base64。比较请求 `ord` 和 `Data` JSON，正式仅排除 `addresslist`。仅模拟器额外排除逐项匹配的五项派生镜像 `address` 和单独返回的 `contract_version`。镜像不符返回 502。覆盖审批、表头、全部明细、类型、缺键及行顺序。无基线返回 `null`，差异返回 `false` 并要求停止 |

隔离写后核对须附 `expected_contract_version`，取 PUT 提交版本，缺少对应详情版本或不相等返回 502。旧版模拟器摘要格式不变，但包含镜像及版本的旧基线不兼容，升级后须在设址前重新采集。不可用写后新基线覆盖写前记录。
| `field_types` | `FkDays` 与 `day_aliases`，`lines` 按原行序返回 `logistics_company` 和 `fields`。每行检查 `sysIcusIInheritIdIidI` 加 `4023/4091/4093/4103/4955/4962`。`exact` 区分 `missing/null/empty_string/blank_string/string_zero/integer_zero/string/number/boolean/object/array`。`other_suffix_keys` 仅列同后缀候选及类型，不等同原字段。物流仅从原键字符串取值 |

编号不符、缺失地址数组、多行、主键异常、地址字段缺少或类型异常、上游拒绝均返回 `502 upstream_error`。调用方必须核对每行物流、地址主键、五项和备注。必核字段缺失或存在歧义时应停止并取得可信等效来源。五项匹配不能覆盖其他差异。

### 客户收货地址与合同收货地址（Web 路径仅离线验证）

这组接口把客户多收货地址列表与合同收货地址设置收敛为显式契约。**当前已完成离线模拟器与本地假上游
验证，以及对真实页面的只读抽查**；列表回调与真实合同读取/写入仍有明确未验边界，详见
[SHIPPING-ADDRESSES.md](SHIPPING-ADDRESSES.md)（含管理员最小脱敏结构采集清单）。
不猜造字段、不用档案地址兜底、不整单覆盖无关字段、不自动反审/重审、不自动重发写请求。

**契约版本**：`shipping-addresses/v1`（`GET /healthz` 的
`features.shipping_addresses.contract_version`）；后续版本只做只增字段，不改变既有字段含义。

配置与能力：

| 环境变量 | 默认 | 作用 |
| --- | --- | --- |
| `ZB_SHIPPING_ADDRESSES_ENABLED` | 关 | 普通构建可启用客户列表，需配置 Web 读取身份及 `ZB_ACCESS_TOKEN` 或 `ZB_SHIPPING_LIST_TOKEN_FILE` |
| `ZB_SHIPPING_LIST_TOKEN_FILE` | — | 受限普通文件（Unix 权限 0400/0600），读入单行非空 Bearer；仅授权客户地址 GET，不启用其他接口鉴权。设置 `ZB_ACCESS_TOKEN` 时列表采用全局令牌 |
| ZB_SHIPPING_CONTRACT_ENABLED | 关 | 合同地址 GET 同时要求列表开关、全局 ZB_ACCESS_TOKEN、ZB_SAVE_USER 和 ZB_SAVE_PASSWORD。全局鉴权影响所有调用方，启用前同步客户端配置 |
| ZB_SHIPPING_ADDRESS_WRITE_ENABLED | 关 | 仅隔离模拟器可写。真实条件保存与锁释放待验证 |

- `features.shipping_addresses.observation_enabled` 表示独立核对开关。`trusted_creation_enabled` 和 `approval_submission_enabled` 目前均为 `false`。下游在建单前核对能力，缺失或为假时不得自动新增并接续设址。原始转发接口不会代调用方执行该预检。
- `GET /healthz` 的 `features.shipping_addresses.{contract_version,simulator,read_enabled,write_enabled}`
  列表看 read_enabled，合同读取看 contract_read_enabled 和 capabilities.shipping.read。缺失按关闭处理。
- **隔离可执行回环入口**（仅离线联调，不连真实智邦）：默认构建不含模拟器入口；隔离二进制需显式
  开启 Cargo 特性，且启动时 `--shipping-simulator` 会硬校验 `ZB_BASE_URL` 必须为
  `127.0.0.1` 或 `[::1]`，监听也必须为回环 IP。模拟客户端禁用代理、自动跳转与传输重试。正式发布二进制不带该特性，仍恒硬禁用。
  ```bash
  cargo build --features shipping-simulator --locked
  # 自测：启动本机假智邦 + 隔离 bridge，覆盖正常/冲突/错误/创建回执/并发/出站账本
  python3 tools/shipping-loopback/loopback.py --bridge target/debug/zhibang-bridge
  # 常驻：打印一行 JSON manifest（bridge/mock/token/features）供本机联调，SIGINT/SIGTERM 退出
  python3 tools/shipping-loopback/loopback.py --bridge target/debug/zhibang-bridge --serve
  ```
  该假上游使用**合成页面夹具**与全列 `cansave=true`，仅用于验证契约、错误语义与回环流程，
  不证明真实页面结构、可保存列或真实写入安全。
- 所有路径的 `{customer_id}` / `{ord}` 必须是规范十进制正整数路径段：`0` 返回 `422 invalid`，
  非数字或带前导零（如 `001`）返回 `400 bad_request`，不会被解释成 `1`。
- 请求/响应 JSON 中 `ord`、`customer_id` 都是 `u64` **数字**（不是字符串）；`PUT` 请求体
  `customer_id` 也必须是 JSON 数字，传 `"7"`/`"001"` 等字符串返回 `400 bad_request`，传 `0`
  返回 `422 invalid`。

#### 本机合成档案与开单客户端

用上面的 `--serve` 命令启动。仅向临时开单进程传入 manifest 的 `bridge` 作为 `ZHIBANG_URL`、`token` 作为 `ZHIBANG_BRIDGE_TOKEN`，使用开单 `mock/e2e-stack.mjs` 的 `CATALOG_FIELDS`、`CONTRACT_LIST_FIELDS`、`CONTRACT_WRITE`、`CONTRACT_POLICY_FIELDS`。`catalog` 为合成档案声明，`simulator=true` 不能用作真实创建授权。

- `POST /sysa/mobilephone/salesmanage/custom/list.asp` 最小示例 `{"cmdkey":"refresh","datas":[{"id":"telord","val":"7"}]}`，商品 `POST /sysa/mobilephone/salesmanage/product/billlist.asp` 将 `telord` 改为 `company`，可加 `ords=1`。两者返回 `body.source.table`。合成客户 7、8 的商品 1 分别为每箱 90、100 元，件价分别 9、10 元，档案单位键 107、106。数量组详情由 `/v1/raw` 读取回环商品页。
- 开单 `/api/quote` 请求可用 `{"customer_id":7,"items":[{"product_id":1,"quantity":3}],"delivery_method":"delivery","logistics_company":"模拟物流","header":{"date":"2026-12-17","invoice_type":"模拟票据","invoice_tax_rate":13}}`，另带唯一 `request_id`。需要选址时加同客 `shipping_selection` 的 `address_id/address_version`，提交 `/api/orders` 时加 `expected` 为本次试算响应。送货需选模拟物流。开单侧还需具备合同写入权限的模拟员工身份、可信归属能力、整数 `CompanyId` 及回执校验。下方创建协议为独立客户端合成证据。

#### GET /v1/customers/{customer_id}/shipping-addresses

普通构建设置 `ZB_SHIPPING_ADDRESSES_ENABLED=1` 后使用既有 Web 读取身份。可在 `ZB_SHIPPING_LIST_TOKEN_FILE` 指向的 0400/0600 普通文件预置专用 Bearer，文件只读取一次，不提供环境变量明文入口。专用令牌只允许该 GET 路径，其他路径不因持有此令牌解锁；若同时设置 `ZB_ACCESS_TOKEN`，列表只接受全局令牌。已有全局鉴权配置可继续使用。唯一 Bearer 缺失或错误返回 401，读取未启用返回 500，回调错误、归属列冲突或分页不完整返回 502。响应 `Cache-Control: no-store`。

成功响应（字段键恒存在；空串/空白单元格归一为 `null`）：

```json
{
  "ok": true,
  "customer_id": 7,
  "addresses": [
    {
      "address_id": "sa_...",
      "address_version": "v1_...",
      "is_default": null,
      "recipient": "张三",
      "mobile": "13800000000",
      "phone": null,
      "address": "示例路 1 号",
      "postal_code": "310000"
    }
  ]
}
```

- 来源：合同添加页 `receiver` linkbox autocomplete 指向 `sendaddresslist.ashx?company={customer_id}`
  （**不是**「收货信息管理」页）；代码先 GET 列表壳，再 POST 同路径
  `?company={customer_id}&jax=zb` 读取列表 JSON。要求壳 `MainList/keyfield=id`。限定候选已验证单客户单页回调，按 `dbname` 读取 7 个必需列，保留完整 `AllAddress`，不使用隐藏的局部 `address`。多页、默认标记与 `company` 服务端隔离仍未验证；
  响应结构不符会显式报错。
- `address_id` 是稳定不透明字符串（`sa_` + 43 位 base64url 哈希），绑定客户与上游行主键；客户端
  只保存/回传，不解析。测试样本里的行主键是合成值，**不是**已实证的真实客户地址主键。
- `address_version` 是 `v1_` + 43 位哈希，绑定客户、`address_id`、全部收件字段与 `is_default`；
  同一地址 ID 任一收件字段变化都会换版本；不包含可逆 PII。
- `is_default` 当前恒为 `null`。单客户列表已见 `IsTelDefault`，网页中两条未勾默认的行均为空串，尚无已知默认项作对照。
- 列表请求按 `company={customer_id}` 查询，页面/表头没有关联客户或供应商列；不在本地按客户名
  或哈希推断归属。客户隔离依赖上游过滤，已有双客样本交叉验证，无法独立证明每行归属。
- 客户不存在与客户没有地址当前不可区分；只有回调结构完整且 `recordcount=0` 时才返回 200 空数组
  （调用方不要把空数组当客户存在证明）。
- 缺表头/必需列（`id/receiver/mobile/phone/AllAddress/zip/DeliveryRemark`）/重复列/缺行主键/
  行主键为 `"0"`/重复行主键/行单元格数与表头数不符/跨页表头变化/分页不全/`__json` 单元格损坏/
  页面结构变化均返回 `502 upstream_error`，绝不返回空数组或残缺列表。

#### GET /v1/contracts/{ord}/shipping-address

```json
{ "ok": true, "ord": 48, "customer_id": 7, "contract_version":"r1", "shipping_address": null }
```

或：

```json
{
  "ok": true,
  "ord": 48,
  "customer_id": 7,
  "shipping_address": {
    "recipient": "张三",
    "mobile": "13800000000",
    "phone": null,
    "address": "示例路 1 号",
    "postal_code": "310000"
  }
}
```

- 数据来源是合同页 `addresslist` 网格（真实列为 `addressId/receiver/mobile/phone/AllAddress/
  zip/DeliveryRemark/Areaid`；空白行哨兵 `addressId=0`/`Areaid="0"`/空 linkbox `__json` 视作空）；
  没有收货信息时 `shipping_address` 为 `null`；存在无法识别/多行内容时返回 `502 upstream_error`，
  不把未知结构当 `null` 或空值。
- 快照不含 `address_id`/`address_version`；不猜未持久化的 ID。
- `contract_version` 是**跨页稳定业务字段白名单**摘要：只投影 ContractDetails（GET 来源页）与
  `contract.ashx?view=Modify`（PUT 写前校验页）两页真实共有且取值一致的合同业务字段
  （`company/htid/title/money1/extras/fkdays/chance/invoicemode/invoiceplan/paybackmode/intro、
  intro1..intro6/person1/person2`，生产 Ord=132 只读实证）。仅 Details 页存在的只读状态字段
  （`spstatus/cursp/complete1name/mzt1/mzt2/planprestatus`）、页面 UI 模式字段（`CKAccModel`）、
  动态 `savetimestamp` 与地址网格行均不参与。字段名比较 trim + 小写；缺失、null、空串与空白串
  归一为同一「空」值；金额/天数字段按数值语义规范化；字段重复或包装畸形拒绝并返回 `502`。
  `company` 只取真实 `customer_id` 主值，绝不用链接标题兜底。写入时仍使用本次 Modify 页返回的
  `savetimestamp` 与叶字段 `b_f_sv_TimeStamp`（叶 `TimeStamp` 在已实测页面为 textbox，每次读取都重新生成的动态令牌，
  真实浏览器
  保存提交当次页面最新值，网关提交第二次读取的值，不用旧值、不删除字段）。
- 合同不存在返回 404。配置缺失返回 500 config_error。ContractDetails.ashx 可能加锁，需在授权窗口确认释放行为。

#### POST /v1/contracts/{ord}/shipping-address-submissions

Modify 表单路线的新合同收货地址修改入口；默认关闭，要求 `ZB_SHIPPING_ADDRESS_MODIFY_ENABLED=1` 及全部正式收货地址读取/写入、全局 Bearer token、合同写入账号开关。模拟器模式不启用。详细请求/回执、严格令牌白名单、账本状态机、部署限制与真实 E2E 证据边界见 [docs/DESIGN-CONTRACT-ADDRESS-MODIFY.md](DESIGN-CONTRACT-ADDRESS-MODIFY.md)。

请求 JSON 只接受 `request_id`（UUIDv4）、`customer_id`、`expected_contract_version`、`expected_address_revision`、`replace_existing` 和 `selection.address_id/expected_address_version`；未知或重复键拒绝。地址快照只能由网关从客户地址列表冻结，不接受任意整单字段。

保存只发一次；不自动重试。写前读取用于身份、来源版本、合同/地址版本与表单状态校验；智邦返回明确的已观察成功回执即记录提交成功，**不再发保存后 GET**，成功响应只包含版本/提交证据，不含伪造或推导的 `shipping_address` 快照（智邦可能规范化地址文本）。明确拒绝返回拒绝；超时、连接异常及未知/重复/非成功响应保持待核/不确定并禁止同请求重发。调用方可显式 GET `/v1/contracts/{ord}/shipping-address` 核验当前状态，账本可通过 `GET /v1/contracts/{ord}/shipping-address-submissions/{request_id}` 查询。新入口使用与旧地址写入、合同明细写入相同的合同锁与待核保护链，旧路由保持兼容。

#### PUT /v1/contracts/{ord}/shipping-address/manual

普通构建按经办人选址保存。`GET /v1/contracts/capabilities` 要求 `shipping.list/read/manual_write` 均为 true。`write_guard=none`，最后一次读取到提交之间的并发保护依赖智邦。健康检查 `features.shipping_addresses.manual_write_enabled` 表示配置可用。

经办人在开单时选一次，销售端冻结客户、地址键和版本。合同归属确认并完成明细补写后，GET 当前合同地址，获取 `address_revision` 和 `contract_version`。空址用 false。已有地址由经办人看过当前值后明确换址才传 true。留空跳过调用。含地区的地址版本绑定地区和备注，升级后需刷新旧缓存。

```json
{
  "expected_address_revision": "来自合同GET",
  "replace_existing": false,
  "selection": {
    "customer_id": 7,
    "address_id": "来自客户列表",
    "expected_address_version": "来自列表address_version",
    "expected_contract_version": "来自合同GET"
  }
}
```

200 返回与 GET 同结构，含版本、地址修订及五项快照。409 查看错误码并重新读取。结果不明或 502/504 时仅 GET 对账，保留待核记录，禁止自动重发。正式页面保存回执不再要求正文恰为 `保存成功`：以 HTTP 200 后独立回读（目标地址引用/地区/五项/备注、`customer_id` 与跨页稳定合同投影一致）为准；回读不满足时保留待核记录并按不确定结果返回。网络超时或非 200 时不自动重发，保留待核记录等待只读 GET 对账。

#### PUT /v1/contracts/{ord}/shipping-address

隔离版请求体必须且只能包含以下四字段。先从核验通过的详情 `Data.contract_version` 冻结整单版本，确认地址 GET 的客户、主键和版本均相同。不得以较新的 GET 版本替代已核版本。整单改回原值也要换版。

```json
{
  "customer_id": 7,
  "address_id": "sa_...",
  "expected_address_version": "v1_...",
  "expected_contract_version": "r1"
}
```

成功响应形状同 GET。须独立重读详情和地址，确认与提交后版本相同并复核整单、审批及五项。条件冲突 409，未决仅对账，不重发。

```json
{
  "ok": true,
  "ord": 48,
  "customer_id": 7,
  "contract_version": "r2",
  "shipping_address": {
    "recipient": "张三",
    "mobile": "13800000000",
    "phone": null,
    "address": "示例路 1 号",
    "postal_code": "310000"
  }
}
```

语义与顺序：

回环客户端示例（仅合成协议）向 `POST /v1/openapi/sale/contract/add` 提交
`{"HTId":"DEMO-001","CompanyName":"样例客户","CompanyId":7,"contractList":[{"ProductName":"模拟商品1","ProductCode":"P001","Num":3,"productUnitName":"箱","Price":90,"Discount":1,"Concessions":0,"InvoiceTypeName":"模拟票据","sysIcusIInheritIdIidI4023":"模拟物流"}]}`。`CompanyId` 必须显式传入整数 7 或 8，`CompanyName` 分别为 `样例客户` 或 `样例客户B`，缺失或无效返回 HTTP 200、`Code=300`，不创建、不设址。预置合同 48 保留，新合同从 49 开始。仅当 `Code=200`、创建响应 `Data.Ord`、完整列表唯一行 `Id`、详情 `Data.ord` 一致，编号、客户名称与客户 ID 均通过校验，才允许继续。创建 `Data` 含 `Ord/HTID/HTId/CompanyId/CompanyName`，列表兼容 `Id/ord` 与 `company/CompanyName`，详情 `Data` 含 `ord/Htid/HTId/CompanyId/CompanyName`。列表 `pagecount` 可省略，存在时必须为整数 1，否则停止设址。模拟详情中的 `CompanyId` 尚无真实证据。

0. **创建回执依赖（调用方必须保证）**：`ord` 必须来自可信创建回执，唯一回查与详情用于交叉核对。
   开单侧应先通过 OpenAPI 创建合同，再用唯一外部编号回查合同列表并确认**恰好一条**、客户与详情
   校验一致，才把该 `ord` 用于本接口；创建响应丢失或编号多条/客户不符/结果不完整时只能只读回查，
   不得重发创建、不得拿其它编号/本地自增数字猜 `ord`。客户 `customer_id` 必须取开单时冻结的
   订单客户；OpenAPI 合同详情没有客户 ID，不能当归属证明。本接口在写前核对合同页
   `Company`（关联主客户）与请求 `customer_id`，不符返回 `409 customer_mismatch`。
   用户未选地址时**完全跳过** `PUT`（不填默认、不清空、不回退档案地址）；合同保持空白，GET 返回
   `shipping_address: null`。
1. 写前重新读取来源客户地址列表：`address_id` 不在当前客户列表（含不存在的行主键；标识绑定
   客户与行主键，其他客户的 ID 也匹配不到）返回 `404 not_found`；`expected_address_version` 与
   当前不一致（包括同 ID 改任一字段）返回 `409 address_changed`；来源地址全空返回
   `422 invalid`。此阶段不打开合同修改页。提交前还会做一次最终来源版本复查，防止合同读取期间
   来源被改后写入旧快照（仍是 `409 address_changed`，零提交）。
2. 地址路径要求整页唯一 `addresslist`。嵌套、残缺、大小写或首尾空白变体的重复节点也视为歧义。GET 和写前检查返回 `502 upstream_error`，保存后遇歧义按未确认处理。旧明细补写接口行为不变。目标仅一行、已有**完全相同**快照且无备注、非零引用或未知非空列时，零提交幂等返回
   `200`（只读确认，即使合同已审批也不会提交保存，不改变审批）；不同/部分人工收货信息或仅备注 ->
   `409 address_conflict`；合同页唯一 `Company` 与请求 `customer_id` 不符 -> `409 customer_mismatch`；
   归属字段缺失/多值/非数字/无法唯一解析 -> `502 upstream_error`（显式解析失败，不猜客户）；
   不可编辑、多行空白行、收货快照列
   `cansave=false` -> `409 state_conflict`；未知/多行内容/合同不存在分别显式报错
   （`502 upstream_error` / `404 not_found`）。这些均发生在提交前，不写任何数据；不调用反审/重审。
   真实页目前只有 `addressId/receiver/Areaid` 可保存，因此快照列写前检查会在真实结构上返回
   `state_conflict`；只有测试离线模拟器可继续写入。
3. 同一上游及 `ord` 在「来源预检 → 合同读/复读 → 提交 → 回读」期间持有独占文件锁。同机共享状态目录的第二个并发 `PUT` 直接返回 `409 state_conflict`，零出站。锁或状态目录不可用、记录损坏、保存前落盘失败同样拒绝提交。真实上游因缺少可靠锁/条件更新证据仍硬禁用，真实进程不会打开
   `view=Modify` 或提交保存。
4. 隔离模拟器重建整单表单，仅更新地址网格的五个收件字段。两次预读分别校验表头和全部网格。
   表头叶控件取值仅接受有浏览器实测依据的形态（生产 Modify 页 `Bill.getBillData` 只读核对，
   规则来源与未验边界见 [REVERSE-ENGINEERING.md](REVERSE-ENGINEERING.md) §3.7）：
   - `textbox`/`hiddenbox`/`intbox`/`editorbox` 缺 `value`（absent value）→ 按空串 `""`
     重建；`defvalue` 是布局默认值，**不代替** `value`；
   - `textlabel` → 仅接受非空 `defvalue`（提交渲染后的 `label.innerHTML`，初始化来源是
     `defvalue`；页面 `value` 可与实际提交值不同、不参与重建）；
   - `button`（页面按钮）与 `nullspace`（布局占位，dbname 常以 `@` 开头）不出现在提交表单，
     省略不提交；
   - 带 `children` 的分组：`dbname` 是布局元数据，只递归子字段；分组自身带 `value` 时按独立
     字段与子字段一并保留；有值控件按表单文本传输（字符串原样，整数/布尔转文本），`__json`
     只接受明确字符串 `fieldvalue` 与可省略的空 `links`。
   - 地址表 `b_f_sv_addresslist` 的整表编码对齐浏览器实测（2026-12-18 生产 Modify 页
     只读运行 `Bill.getBillData`）：按 cansave 列序列化，真实页即 `addressId/receiver/Areaid`
     三列、字段分隔 `01 03`、行分隔 `02 04`、空白行 0 哨兵；`receiver` 单元格提交**空串**
     （linkbox 隐藏 input fieldvalue，收件人显示名不进入表单，服务端按 `addressId` 派生），
     `Areaid` 提交来源地址的真实地区键；选址后页面网格模型虽是完整 8 列但不进入提交
     序列化。真实保存请求带 `__uilayout`，网关不发送（无可稳定复现的
     取值，且服务端可省略，见 [REVERSE-ENGINEERING.md](REVERSE-ENGINEERING.md) §3.7）。
   其余缺值（含缺/null/空 `defvalue` 的 `textlabel`）、显式 `null`、未知或缺失 `uitype`、
   畸形或带关联包装，以及对象/浮点值、控制分隔符、父值无法无损还原、父值分组缺 dbname、
   子字段与表头重名、表头字段重复、行宽与列数不符、表格声明与网格不一一对应、不可保存列等
   无法无损保留的情况仍返回 `502 upstream_error`（fail closed，零提交，拒绝信息只含
   dbname/uitype/原因分类、不含字段值）。两次生成的表单不同则返回 `409 state_conflict`：
   仅豁免每次读取都重新生成的动态令牌 `__billsavetimestamp` 与叶字段 `b_f_sv_TimeStamp`
   （复读期间仅这两个键的值变化不是业务冲突，提交表单带复读后当次页面的最新令牌，对齐
   真实浏览器保存语义；键名比较 trim + 忽略大小写），其余任何键的值或形状差异，包括
   明细/物流网格单元格与表头字段，仍拒绝。两种情况均不提交。
   真实正式写入口当前硬禁用，如实保留：本条规则变化不改变任何写入门禁，不代表生产写启用；
   隔离模拟器写入仍仅限本机回环。
   写请求只发送**一次**；即使响应是登录页/会话失效也只会标记会话失效并回读对账，绝不自动重发
   保存 POST。
5. 提交后：回读确认目标快照（客户归属一致且五个字段 `recipient/mobile/phone/address/postal_code`
   全等，且仅一行、无备注、非零地址或地区引用、未知非空列）。隔离模拟器的回读还须与提交前第二次
   读取的页面 JSON 一致，仅忽略根 `savetimestamp` 和唯一 `addresslist` 的行内容；账期、审批、
   备注格式、明细、缺键和类型变化都不能通过。正式回读（提交前为 Modify 页、回读为 ContractDetails
   页）改为同一跨页稳定合同投影（`contract_version` 相等）确认非地址业务字段未变化，不因两页布局、
   控件形态或仅详情页存在的状态字段差异误判回读不一致。全部确认才返回 `200`（模拟器包含提交超时
   但上游实际已生效、或上游提示重复但回读已生效的情形；正式仅在 HTTP 200 后立即独立回读，
   不要求正文恰为 `保存成功`）；保存成功但回读不符 -> `502 readback_mismatch`；上游明确拒绝 ->
   `409 upstream_rejected`；重复提交提示且回读未确认 -> `409 upstream_duplicate`；临时错误/
   无法识别响应/非超时连接异常 -> `502 upstream_uncertain`；超时且回读未确认 ->
   `504 upstream_timeout`。提交后的异常/否定不代表零提交，`error.hint` 提示先 GET 对账、
   禁止自动重发；网关自身也不会盲重发写请求，不会在错误里泄漏上游原始响应或 PII。正式网络超时/
   非 200 不重发也不内联回读，保留待核记录等待只读 GET 对账。
   地址 GET 仍只提供五项快照及归属，不能替代整单对账。模拟器可读取待审批的已填地址，`receiver` 可取唯一无冲突的 `links[0].title`，冲突或多链接显式报错。PUT 无审批人参数，不提交审批。真实 Web 设址后出现待审批及额外字段差异，详情见 [脱敏记录](SHIPPING-ADDRESSES.md)。
6. 操作时序：销售端先按第 0 步拿到可信 `ord` 并冻结 `customer_id`；未选地址时完全跳过本接口；
   用户选了地址才对新建合同调用 PUT，响应成功时核对返回的五个字段；超时/提交后错误只调用
   `GET /v1/contracts/{ord}/shipping-address` 对账，禁止自动重试 PUT。

#### 未确认提交与只读对账

- POST 前在 `ZB_STATE_DIR/shipping-writes-v1` 以独占创建方式写入 `.pending`，文件和目录均同步后才发送。每条 81 字节，含 16 字节随机代号、32 字节待核摘要、格式字节及绑定文件键的校验摘要。异版、版本未知、旧 80 字节格式、残缺或校验失败均不核销。未确认时后续合法 PUT 一律 `409 state_conflict`，零上游请求。两次写前复读均先检查版本，再判断同址幂等。
- **模拟器**待核摘要域为 `simulator-shipping-pending-v1`：客户 + 目标五项 + 整单基线 + 本次提交版本的 SHA-256。仅在写请求结束后发起的独立 GET 可核销同一次待对账记录：目标五项、客户、单行无额外内容及整单基线同时匹配。GET 返回 `200` 仅表示当前地址可读，空地址、只匹配五项或其他字段变化均不能解除阻止。
- **正式**待核摘要域为 `formal-shipping-pending-v1`：域分隔地绑定本次目标地址（合同、客户、来源行主键、地区、五项快照与备注），不含页面布局，也不落盘任何 PII 明文（仅 32 字节摘要）。只读 GET 读取当前合同地址后，若能在锁下用当前唯一已占用、无未知内容的地址行安全重算出同一摘要，则核销该待核记录；当前地址不匹配（空、未知、多行、地区或快照不同）则保持阻断，交人工核对整单与提交记录。
- 核销不会补写或触发重试；单合同单发锁与禁止自动重试语义保持不变。
- 待对账记录无自动过期。同机重启须复用原持久目录与上游 origin。模拟器以规范化协议、主机和端口代表单账套，连同合同号散列成文件键，不按登录账号分锁。相同 origin 下不同路径保守共用锁。不同目录、别名、端口、跨机或不支持可靠文件锁的共享存储不提供协调保证。真实账套标识、其他写入方及上游条件更新仍未验证，生产写入门禁（`ZB_SHIPPING_ADDRESS_WRITE_ENABLED` 等）保持显式开启才可用。

### GET /v1/fields/{dbname}/options

按 `dbname` 读取智邦后台为自定义字段配置的下拉选项，供开单页「业务类型」等下拉实时渲染。
`dbname` 就是智邦页面里的字段名，**不要求**拼 `@contractlist_` 前缀：网关会在整份合同添加页的
`PageInitParams` 里递归查找同名字段，明细网格 `headers`、表头 `groups` 字段、内置字段都能命中。

**鉴权**：与其它 `/v1/*` 接口一致；设置 `ZB_ACCESS_TOKEN` 后要求
`Authorization: Bearer <token>`。

**数据来源**：只读

```
GET /SYSN/view/sales/contract/contract.ashx?view=Add
```

这个页面只读、不加锁、不产生单据。**绝不使用** `view=Modify` 的合同修改页取选项：那是写操作会话，
会给合同加锁，还需要 `ZB_SAVE_USER` 权限。取选项只用网关的 `ZB_WEB_USER` 只读 Web 会话。

查询参数：

| 参数 | 必填 | 默认 | 说明 |
| --- | --- | --- | --- |
| `refresh` | 否 | — | `1`（或 `true`）= 绕过 TTL 强制抓取一次 |

成功响应：

```json
{
  "ok": true,
  "dbname": "sysIcusIInheritIdIidI4102",
  "label": "业务类型",
  "options": [
    { "value": "正常", "label": "正常" },
    { "value": "赠送", "label": "赠送" },
    { "value": "样品", "label": "样品" }
  ],
  "fetched_at": "2026-12-08T21:30:00+08:00",
  "stale": false
}
```

- `label` 取字段的 `title`；`options[].value` 取页面里的 `v`，`options[].label` 取 `n`，顺序与页面一致。
  如果页面配置了空选项（`v`/`n` 都是空串），接口会原样返回；调用方渲染下拉时应自行过滤空值。
- `fetched_at` 是**上次成功抓取**的时间，RFC3339 带 `+08:00` 本地偏移。
- `stale=false` 表示本次返回的是新鲜值或 TTL 内缓存；`stale=true` 表示本次刷新失败，返回的是
  上次成功值（`fetched_at` 不前进）。

错误：

| code | HTTP | 场景 |
| --- | --- | --- |
| `unauthorized` | 401 | 未带/带错 Bearer Token |
| `field_not_found` | 404 | `dbname` 在添加页里不存在，或存在但没有 `source.options`（不是下拉） |
| `upstream_error` | 502 | 添加页打不开、没有 `PageInitParams`、整页找不到任何下拉选项（页面结构变化），且没有可回退的旧值 |

**缓存与刷新语义**：

- 缓存的是**整份添加页解析结果**，一次抓取服务所有 `dbname`；默认 TTL 300 秒，可用
  `ZB_FIELD_OPTIONS_TTL_SECONDS` 调整，`0` 表示不缓存、每次请求都重新抓。
- 单飞：并发请求只触发一次上游抓取，并发 `refresh=1` 也只抓一次。
- 启动时不预热，首次请求才抓；`refresh=1` 强制抓一次。
- TTL 过期后刷新失败：有上次成功值 → `200` + `stale: true`；从未成功过 → `502 upstream_error`。
- 刷新失败不会清掉旧值；下一次请求会继续尝试刷新。

### GET /v1/logistics-companies

实时物流公司列表，供开单页「交付方式=送货」的物流公司下拉。数据来自智邦「设置物流公司」页
（`/SYSN/view/store/sent/ExpressCompany.ashx`）+ WebForms 列表回调 `?jax=zb`（协议见
[REVERSE-ENGINEERING.md](REVERSE-ENGINEERING.md)），走网关的只读 Web 会话（`ZB_WEB_USER`），
不新增凭据。

查询参数：

| 参数 | 说明 |
| --- | --- |
| `refresh` | `1` 或 `true`：跳过缓存，强制抓取一次；其它值按 false 处理 |
| `enabled_only` | `1` 或 `true`：只返回启用（`isStop=0`）的公司 |

响应：

```json
{
  "ok": true,
  "count": 387,
  "enabled_count": 41,
  "fetched_at": "2026-12-09T22:07:32+08:00",
  "stale": false,
  "companies": [
    {
      "id": 974,
      "name": "苏州尹维奇",
      "code": "",
      "importance": 389,
      "enabled": true,
      "manual": true,
      "connected": false
    }
  ]
}
```

- `count` 是**本次返回**的条数（`enabled_only=1` 时等于 `enabled_count`）；`enabled_count`
  始终是全量启用条数。
- `name`：去掉页面里的 HTML 标签，并剥离结尾的「（手动）」「（未对接）」后缀。
- `manual`：页面标了「（手动）」，表示这条是人工维护的、不来自对接同步。
- `connected`：是否已对接第三方运单接口。**只有没有任何后缀的记录才是 `true`**；结尾有
  「（未对接）」时 `connected=false, manual=false`，结尾有「（手动）」时
  `manual=true, connected=false`（人工维护的同样没有运单接口）。
- `code`：统一社会信用代码，页面为空时返回 `""`（不是 null）。
- `importance`：重要指数（页面 `gate1`），整数。空值按 `0`（不打日志）；整数写法直接使用；
  `389.0` 这类浮点写法按浮点解析后取整；其它非数字按 `0` 并打 `warn`，不会因为一条脏数据让
  整份列表失败。
- `enabled`：`isStop == 0`。`isStop` 不是 `0`/`1`（或为 null）时回退看 `Stoptxt` 的
  「启用」/「停用」文本；两者都无法判定才算解析失败。
- 列按响应里的 `headers[].dbname` 取，**不依赖列顺序**（智邦会随 `pagesize` 调整列顺序）。

**缓存与刷新语义**（与 `/v1/fields/{dbname}/options` 一致）：

- 缓存整份列表，默认 TTL 300 秒，可用 `ZB_LOGISTICS_TTL_SECONDS` 调整，`0` 表示每次请求都
  重新抓；启动不预热，首次请求才抓。
- 单飞：并发请求只触发一次上游抓取，并发 `refresh=1` 也只抓一次。
- 分页：一次抓取按 500 行/页翻页取完，最多 50 页；整次抓取有总预算（约
  `ZB_HTTP_TIMEOUT_SECONDS × 6`，最低 60 秒），等待方上限再加 30 秒。列表很大或链路很慢时
  会在预算处判失败（有旧值 `stale`，没有则 `502`），可以调大 `ZB_HTTP_TIMEOUT_SECONDS`。
- TTL 过期后刷新失败：有上次成功值 → `200` + `stale: true`（`fetched_at` 与数据保持上次成功
  的值）；从未成功过 → `502 upstream_error`。刷新失败不会清掉旧值。
- 列按 `headers[].dbname` 取；列表按 `id` 去重后必须与第一页 `recordcount` 相等。解析不到
  `headers`/`rows`、缺少必需列、有重复行或分页只取到部分行时：**有上次成功值 → `200` +
  `stale: true`（保留旧数据）；没有旧值 → `502`**，不会返回空列表或残缺列表冒充成功。

| 错误码 | 场景 |
| --- | --- |
| `unauthorized` | 缺少或错误的 Bearer Token |
| `upstream_error` | 页面或 `?jax=zb` 回调失败、返回非 JSON、缺少必需列或 `rows` 为空、分页取不全；带 hint。有上次成功值时改为 `200` + `stale: true` |

---

### 商品可开具票据类型

`GET /v1/products/{product_id}/invoice-types` 按商品正整数 ID 实时查询，沿用网关通用鉴权和智邦 Web 商品查看权限。

```json
{"ok":true,"product_id":2139,"invoice_types":["增值税专用发票（13%）","增值税专用发票（9%）","增值税专用发票（6%）"]}
```

销售预览按商品去重后串行读取，核对返回 ID，逐行检查 `InvoiceTypeName` 与列表名称精确匹配。多商品共用票据时取交集。200 且 `invoice_types: []` 表示档案字段为空，所选票据兼容性待确认。字段结构异常返回 502。编号格式错误返回 400，零返回 422。全局选项仅用于展示。

## 4. 转发（智邦已有接口）

网关不重新发明智邦接口。调用方把原来的路径换成网关前缀即可，网关负责鉴权注入、失效重登、缓存与日志。

### 4.1 OpenAPI：ANY /v1/openapi/{path}

目标：`{ZB_BASE_URL}/webapi/v3/{path}`，注入 `ZBAPI-Token` 头（网关自己登录取 token）。

```bash
curl -s -X POST localhost:8099/v1/openapi/sales/contract/detail \
  -H 'Content-Type: application/json' \
  -d '{"ord": 123456}'
```

- 方法、查询串、请求体、`Content-Type` 原样透传；
- 响应状态码、`Content-Type`、响应体原样返回（不包 `ok` 信封）；
- 请求头里已带 `ZBAPI-Token` 时按调用方身份转发（见 1.5），不会覆盖；
- 调用方没带 token 时用网关账号；若网关也没配 `ZB_API_USER`/`ZB_API_PASSWORD`，直接返回
  `500 config_error`（带可操作 `hint`），不会拿空账号去请求智邦；
- 网关身份 GET/HEAD 和已知只读 `POST /webapi/v3/sales/contract/detail` 收到明确失效信封（Code 400/401 和匹配的 Msg）时重新登录并重试一次。写入只清理对应失效缓存，合同新增单次发送，不跟随跳转。业务文本不触发重登。
- GET 且路径命中 `ZB_FORWARD_CACHE_PATHS` 时走 TTL 缓存，带 `x-bridge-cache`。

**兼容别名**：`ANY /webapi/v3/{path}` 与上面完全等价。把主系统的 `ZHIBANG_URL` 指向网关后，
原有 `/webapi/v3/...` 调用不需要改路径。

### 4.2 移动端：ANY /v1/mobile/{path}

目标：`{ZB_BASE_URL}/sysa/mobilephone/{path}`。智邦的商品、客户、合同列表都走这组接口。

与 OpenAPI 的区别：移动端用**请求体里的 `session` 字段**鉴权，不是请求头。

- 请求体里 `session` 为空或缺失：网关填入自己的 token，失效自动重登并重试一次（`gateway` 身份）；
- 请求体里 `session` 非空：原样透传，不做替换（`caller` 身份，主系统按用户会话调用的场景）；
- 请求体 `session` 为空/缺失、且网关没配 OpenAPI 账号时：返回 `500 config_error`，不访问智邦。

```bash
curl -s -X POST localhost:8099/v1/mobile/salesmanage/product/billlist.asp \
  -H 'Content-Type: application/json' \
  -d '{
        "session": "ignored",
        "cmdkey": "refresh",
        "datas": [
          {"id": "company", "val": "4787"},
          {"id": "pagesize", "val": 10},
          {"id": "pageindex", "val": 1}
        ]
      }'
```

- 请求体不是 JSON 对象时原样透传（不注入 session）；
- 智邦返回「需要登录 / 会话已失效 / 会话凭证版本过低」时自动重登并重试一次；
- 响应体原样返回（移动端响应结构是 `{"header":...,"body":{"source":{"table":...}}}`）。

**兼容别名**：`ANY /sysa/mobilephone/{path}` 等价。

### 4.3 逆向排障：GET /v1/raw?path=/SYSN/...

原样返回一个 Web 页面的文本，只用于确认"页面结构变了"这类问题。不带任何解析，也不触发重登判断
（可以专门抓登录页看验证码开关状态）。

```bash
curl -s 'localhost:8099/v1/raw?path=/sysn/view/init/login.ashx' | grep -o '"IsOpenVerifyCode":[a-z]*'
```

限制：`path` 必须是站内绝对路径（以 `/` 开头且不含 `://`），防止被当成开放代理。

---

## 5. 主系统接入对照表

原 `erp-sales-ordering` 的调用与网关路径的对应关系：

| 原调用 | 网关路径 | 说明 |
| --- | --- | --- |
| `{ZHIBANG}/sysa/mobilephone/...` | `{GATEWAY}/sysa/mobilephone/...` | 路径不变（兼容别名），请求体里的 session 随便填 |
| `{ZHIBANG}/webapi/v3/...` | `{GATEWAY}/webapi/v3/...` | 路径不变（兼容别名） |
| `{ZHIBANG}/webapi/v3/ov1/login` | 不需要 | 网关自己登录，主系统不再持有智邦会话 |
| 取价 | `{GATEWAY}/v1/price-schemes/lookup` | 新接口；未命中时回退到 `unitPrices` |

建议接入顺序：

1. 先把 `ZHIBANG_URL` 指向网关（完全透传，行为不变）；
2. 再把取价切到 `/v1/price-schemes/lookup`；
3. 最后删掉主系统里的智邦登录与会话缓存代码。

### Rust 调用示例

```rust
#[derive(serde::Deserialize)]
struct Envelope<T> { ok: bool, lookup: Option<T> }

#[derive(serde::Deserialize)]
struct Lookup {
    found: bool,
    price_e4: Option<i64>,
    unit_id: u64,
    unit_name: Option<String>,
    effective_now: bool,
}

async fn price(
    http: &reqwest::Client,
    gateway: &str,
    customer_id: u64,
    product_id: u64,
    unit_id: u64,
) -> anyhow::Result<Option<Lookup>> {
    let value: Envelope<Lookup> = http
        .get(format!("{gateway}/v1/price-schemes/lookup"))
        .query(&[
            ("customer_id", customer_id.to_string()),
            ("product_id", product_id.to_string()),
            ("unit_id", unit_id.to_string()),
        ])
        .send()
        .await?
        .json()
        .await?;
    Ok(value.lookup.filter(|l| l.found && l.effective_now))
}
```

---

## 6. 兼容性承诺

- `/v1/*` 下的字段**只增不改**：新增字段不视为破坏性变更；删除或改语义需要主系统同步升级并记进本文件。
- 转发接口（`/v1/openapi`、`/v1/mobile`、兼容别名）的响应体是智邦原文，网关不承诺其结构——但也不改写。
- 错误码是稳定枚举；新增错误码会在本文件登记。
- 镜像文件格式（`price-schemes.json`）属于内部实现，可以随版本变化；升级不要求清空它，反序列化失败会自动从空镜像重建。
