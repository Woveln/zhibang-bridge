# 架构

## 1. 定位

`zhibang-bridge` 是一个**旁路进程**：它不存业务数据、不做业务判断，只做三件事——

1. **翻译**：把智邦的两种鉴权方式（Web Cookie、OpenAPI Token）收敛成"调用方无需关心"；
2. **补齐**：智邦没有的接口（价格方案）由它逆向读取并在本地提供；
3. **兜底**：会话失效自动重登、重复读取走缓存、所有请求有日志。

```
┌────────────────────┐        HTTP/JSON        ┌──────────────────┐      HTTP       ┌──────────────┐
│ erp-sales-ordering │ ──────────────────────▶ │  zhibang-bridge  │ ──────────────▶ │  智邦 ERP     │
│ 开单 / 审核 / 报表  │  /v1/... 或透传路径      │  127.0.0.1:8099  │  Cookie/Token   │ 192.168.2.49 │
└────────────────────┘                         └──────────────────┘                 └──────────────┘
                                                        │
                                                        ├── var/price-schemes.json（价格方案镜像）
                                                        └── 结构化日志（stdout）
```

**非目标**：

- 不做权限、不做多租户、不存订单；
- 不缓存写操作，不重放写请求（写请求失败就是失败，避免重复建合同）；
- 不做单位换算、不做阶梯价计算——那是业务系统的事，网关只提供原始数据。

## 2. 模块

| 模块 | 职责 | 关键点 |
| --- | --- | --- |
| `config.rs` | 环境变量 → 强类型配置 | 凭据支持 `*_FILE`；Web 账号缺失启动即失败，OpenAPI 账号缺失仍可启动（转发时按需返回 `config_error`） |
| `crypto.rs` | 登录表单编码 + `ord` 掩码 | 纯函数，可单测；算法见 [REVERSE-ENGINEERING.md](REVERSE-ENGINEERING.md) |
| `session.rs` | Web 会话：登录、缓存 Cookie、失效标记 | 单飞（同一时刻只有一个登录请求），失败保留 `last_error` |
| `upstream.rs` | 所有对智邦的出站请求 | Web 页面读取、OpenAPI 转发、移动端转发、TTL 缓存 |
| `schemes.rs` | 方案页解析、镜像、取价、定时同步 | 解析按列名不按下标；同步失败不覆盖旧镜像 |
| `fields.rs` | 合同添加页字段下拉选项 | 只读 `view=Add`、绝不读 `view=Modify`；整页缓存 + 单飞 + `stale` 回退；递归按 `dbname` 查找 |
| `shipping.rs` | 客户多收货地址与合同收货地址读取/设置契约 | 合同版本为跨页稳定业务字段白名单投影（ContractDetails 与 Modify 两页共有字段，Ord=132 实证）；隔离模拟器 + 合成假上游验证；`shipping/journal.rs` 通过同机共享目录锁及持久化待对账记录协调进程，不替代上游锁；写请求单次不重发，提交后只回读对账 |
| `cache.rs` | 极简 TTL 缓存 | 容量上限 256，惰性淘汰 |
| `routes.rs` | HTTP 路由、鉴权中间件、错误映射 | 响应信封在这里统一；鉴权有路径白名单（仅 `/healthz` 豁免）；转发前做网关身份预检 |
| `error.rs` | 统一错误类型 | `ApiError{status,code,message,hint}` |
| `main.rs` | 装配、日志、定时任务、优雅退出 | 启动即刷新一次镜像 |

依赖方向是单向的：`routes → {upstream, schemes, fields} → {session, crypto, cache} → config`，没有反向引用。

## 3. 启动序列

```
读环境变量 ──▶ 初始化日志 ──▶ 建 reqwest Client
                                   │
                    载入 var/price-schemes.json（失败则空镜像）
                                   │
                    绑定端口 ──▶ 打印路由表 ──▶ 后台刷新镜像（不阻塞监听）
                                   │
                              等待 Ctrl-C
```

设计取舍：**镜像刷新不阻塞启动**。网关先能接请求（哪怕镜像还是旧的），刷新成功后再替换。
这与"审核必须拿到最新价"并不冲突——审核用的是订单快照，不是实时价。

## 4. 数据流

### 4.1 价格方案同步（每 `ZB_SCHEME_SYNC_SECONDS` 或手动）

```
Syncer::refresh(reason)
  ├─ collect：登录（复用 Cookie，失效则重登）
  │    ├─ 读取 CustomerPriceSchemesList.ashx 全部分页并收集 ID 列
  │    │    └─ 若配置 ZB_SCHEME_IDS，则跳过列表并使用显式白名单
  │    ├─ 逐个 GET /SYSN/view/sales/ladderPrice/CustomerPriceSchemes.ashx?ord=<掩码>&view=details
  │    │    ├─ 页面 < 20KB 或没有 PageInitParams → skipped
  │    │    └─ 解析成功 → 收集；解析失败 → failures + 失败样例
  │    └─ 只读上游，不碰镜像
  └─ commit：
       ├─ 判定：failures>0 或 parsed==0 → 写 last_error、返回错误、保留旧镜像（不写盘、不前进 refreshed_at）
       └─ 通过：排序 → 写 tmp → rename → 替换内存（原子），清 last_error
```

为什么全量替换而不是增量：方案是"整套生效"的对象，删掉一行和改一行从页面层面无法区分；
全量替换最简单也最不容易出现"幽灵行"。

为什么"全有或全无"：部分方案解析失败时替换镜像，会让某些客户/商品悄悄丢价，比整次失败更难发现。
失败时旧镜像继续服务，`refreshed_at` 不前进，监控按新鲜度告警。
`parsed` 是本次成功解析数，`schemes` 是替换后镜像总数（成功时二者相等）；失败时偏向错误，不会返回这两个字段。

### 4.2 取价（`/v1/price-schemes/lookup`）

```
读镜像（RwLock 读锁）
  └─ 过滤：客户在方案客户表 ∧ 商品 Id 相等 ∧ (单位不限 ∨ 单位相等)
       └─ 排序：(是否有效, 重要指数) 取最大
            └─ 返回价格 + 有效期 + 来源
```

过滤只看「客户表包含该客户」「商品 Id」「单位」，**不校验 `customer_dimension`**：维度字段只原样透传，
非 `2` 维度的方案只要客户表含该客户也会命中（已知限制，见 [docs/API.md](API.md) 取价规则）。

纯内存操作，微秒级；不发起任何网络请求。**镜像的新旧由 `refreshed_at` 暴露给调用方**，
调用方可以据此决定是否强制刷新（`POST /v1/price-schemes/refresh`）。

### 4.3 OpenAPI 转发

```
/v1/openapi/{path}
  ├─ 拼 /webapi/v3/{path}（含查询串）
  ├─ GET + 前缀命中缓存 → 直接返回（x-bridge-cache: hit）
  ├─ 需要网关身份但没配 OpenAPI 账号、调用方也没带 token → 500 config_error（不发上游）
  ├─ 取 token（内存缓存，默认 30 分钟；失效则重登；登录锁串行化，并发失效只登录一次；
  │           登录失败后 3 秒冷却，期间的等待者直接复用同一个错误，避免 N×超时串行）
  ├─ 发请求（ZBAPI-Token 头）
  ├─ 响应含「token无效 / token expired / token失效 / 会话凭证版本过低」→ 清 token、重登、重试一次
  └─ 原样回传状态码/Content-Type/body
```

### 4.4 移动端转发

```
/v1/mobile/{path}
  ├─ 拼 /sysa/mobilephone/{path}
  ├─ body.session 为空/缺失且网关没配账号 → 500 config_error（不发上游）
  ├─ 取 token（与 OpenAPI 共用）
  ├─ 请求体是 JSON 对象 → 把 session 字段替换成 token
  ├─ 响应含「需要登录 / 会话已失效 / 会话凭证版本过低」→ 重登、重试一次
  └─ 原样回传
```

网关**不缓存**移动端请求：它们几乎都是 POST，且同样的参数在不同时间可能返回不同结果（分页、库存）。

### 4.5 字段下拉选项

```
GET /v1/fields/{dbname}/options
  ├─ TTL 内命中整页缓存 → 直接按 dbname 取
  ├─ 需要抓取：GET 合同添加页 /SYSN/view/sales/contract/contract.ashx?view=Add
  │    └─ 只读页，不加锁、不产生单据；绝不改成 view=Modify
  ├─ 提取 window.PageInitParams[0] → 递归索引所有带 source.options 的字段
  ├─ 成功：替换整页缓存，fetched_at=本次时间
  └─ 失败：有上次成功值 → 200 + stale:true；没有 → 502 upstream_error
```

缓存的是整页而不是单个字段；并发请求共享同一次抓取（单飞），`refresh=1` 只让当前这一批请求
重新抓一次。启动时不预热，避免部署时额外访问智邦。

### 4.6 物流公司列表

```
GET /v1/logistics-companies
  ├─ TTL 内命中整份列表缓存 → 直接返回（enabled_only 在内存里过滤）
  ├─ 需要抓取：GET /SYSN/view/store/sent/ExpressCompany.ashx
  │    └─ 取 PageInitParams[0].listview.viewstate（DOM 隐藏域 __viewstate_lvw_MainList 的来源）
  ├─ POST 同路径 ?jax=zb（WebForms 列表回调），500 行/页，按请求的 pageindex 翻页
  │    └─ 列按 headers[].dbname 取值；按 id 去重后必须等于第一页 recordcount，否则报错
  ├─ 成功：替换整份列表缓存，fetched_at=本次时间
  └─ 失败：有上次成功值 → 200 + stale:true；没有 → 502 upstream_error（带 hint）
```

与字段下拉选项同一套缓存语义（单飞、TTL、stale 回退、启动不预热），只是缓存对象是整份列表；
解析不到 `headers`/`rows`、缺必需列、重复行或分页取不全时：无旧值 → 502，有旧值 → 200 + `stale:true`。

### 4.7 收货地址（隔离模拟器，真实进程硬禁用）

```
GET  /v1/customers/{id}/shipping-addresses
  └─ GET sendaddresslist.ashx?company=id（壳）→ POST 同路径 ?company=id&jax=zb（分页回调）
       └─ 按 headers[].dbname 解析 7 列；缺列/重页/主键异常/分页不全显式 502

GET  /v1/contracts/{ord}/shipping-address
  └─ GET ContractDetails.ashx?ord=... → 解析 Company/SpStatus/addresslist（真实页 lockwatch 未验，禁用）

PUT  /v1/contracts/{ord}/shipping-address
  ├─ 按上游 origin 和 ord 获取独占文件锁并检查待对账记录（覆盖整个读改写回读窗口；第二个并发请求 409 state_conflict，0 出站）
  ├─ 来源列表重读并校验 address_id + expected_address_version（不符 409 address_changed）
  ├─ 合同 Modify 读（跨页白名单版本与 GET 的 ContractDetails 版本比对）→ 再次复读（表单对账仅豁免
  │   每读必变令牌 `__billsavetimestamp`/`b_f_sv_TimeStamp`，其余差异仍拒；提交带最新令牌）→ 最终来源复查 → 持久化核对摘要与代号 → 单次 POST 保存（不因登录页重发）
  ├─ 提交后回读 ContractDetails：模拟器比对整单基线与提交版本时间戳；正式比对跨页稳定合同投影
  │   （contract_version 相等）、customer_id 与目标地址引用/快照，均匹配才核销同代记录并返回 200
  └─ 结果不明/超时/拒绝/重复/回读不符按契约返回并提示先 GET 对账，不盲重发；只读 GET 可在
      目标地址命中时核销正式待核记录（formal-shipping-pending-v1 域摘要）
```

真实进程因列表无客户列、`company` 过滤未验、合同页 `lockwatch` 与真实可保存列未验而硬禁用；
隔离入口仅在 `--features shipping-simulator` 构建且 `--shipping-simulator` 启动、`ZB_BASE_URL`
为回环地址时可用（`tools/shipping-loopback/loopback.py`）。调用方必须在 OpenAPI 创建后经唯一
回查/详情校验拿到可信 `ord`，未选地址时完全跳过 PUT。详见
[SHIPPING-ADDRESSES.md](SHIPPING-ADDRESSES.md)。

## 5. 并发与状态

| 状态 | 存放 | 并发控制 |
| --- | --- | --- |
| Web Cookie | `SessionManager` 内存 | `tokio::Mutex` + 登录单飞锁 |
| OpenAPI token | `Upstream` 内存 | `tokio::Mutex` |
| 价格方案镜像 | 内存 + `var/price-schemes.json` | `tokio::RwLock`，写时先落盘再替换内存 |
| 转发缓存 | 内存 | `tokio::Mutex`（临界区极小） |
| 字段下拉选项 | 内存（整页解析结果） | `TtlSingleFlight`：`tokio::Mutex` + `watch`，抓取在独立任务里单飞 |
| 物流公司列表 | 内存（整份列表） | 同上（`TtlSingleFlight`），抓取有总预算，领队被取消不会挂死 |

进程是**无状态可丢**的：删掉 `var/` 只会让网关重启后第一次刷慢慢一点，不影响正确性。

多实例部署：目前不支持共享镜像，多个网关实例各自刷新（智邦侧只是多几次只读 GET）。
如果确实需要多实例，见 [OPERATIONS.md](OPERATIONS.md#多实例)。

## 6. 失败语义

| 场景 | 行为 | 调用方看到 |
| --- | --- | --- |
| Cookie 失效 | 标记 `expired`，下次请求重登并重试一次 | 正常响应（多花一次登录时间） |
| 重登失败 | 不重试，返回 `upstream_error` | 502 + 具体原因 |
| 方案同步失败 | 保留旧镜像，`last_error` 记录 | `/healthz` 可见；取价仍用旧价 |
| 方案同步部分失败 | 视为整次失败，不覆盖（错误文案带计数与失败样例） | 502 `upstream_error`；取价仍用旧价 |
| 方案同步解析为空 | 视为失败，不覆盖 | 同上（防止把镜像刷成空） |
| 有效期字段缺失/格式非法 | 该方案解析失败 → 整次刷新失败 | 同上；修好前镜像冻结 |
| 需要网关身份但未配 OpenAPI 账号 | 不发上游，返回 `config_error` | 500 + 可操作 `hint` |
| 转发 token 失效 | 重登重试一次 | 正常响应或 502 |
| 智邦超时 | 不自动重试（写操作可能已生效） | 502 `upstream_error` |
| 字段选项刷新失败、有旧值 | 保留上次成功整页结果 | 200 + `stale:true`，`fetched_at` 不前进 |
| 字段选项刷新失败、无旧值 | 不伪造空数组 | 502 `upstream_error` |
| 物流公司列表刷新失败、有旧值 | 保留上次成功整份列表 | 200 + `stale:true`，`fetched_at` 不前进 |
| 物流公司列表去重后行数≠recordcount | 视为失败，不伪造列表 | 无旧值 → 502；有旧值 → 200 + `stale:true` |

**写操作永不自动重试**——这是刻意设计的：智邦合同写入没有幂等键，重复提交会生成重复合同。

## 7. 如何新增一个逆向接口

以"新增：读取客户信用额度"为例：

1. 在浏览器里打开目标页面，确认它**一个 GET 就返回完整数据**（如果是 ajax 分片，先想办法一次拿全）；
2. 用 `/v1/raw?path=...` 把页面抓下来，存成测试固件；
3. 在 `schemes.rs` 同级新建 `credit.rs`：`parse_page(html) -> Result<T>`，按 `headers.dbname` 取值，不写下标；
4. 解析函数配上 1 个"合成页面"单测 + 1 个"结构变化必须报错"单测；
5. 在 `routes.rs` 加 `GET /v1/credit/{customer_id}`，返回 `{"ok":true,...}`；
6. 在 [API.md](API.md) 补契约、在 [REVERSE-ENGINEERING.md](REVERSE-ENGINEERING.md) 补页面结构与字段映射；
7. 如果数据变化慢，加进定时同步；如果变化快，每次实时读（注意登录频率）。

硬性要求：解析失败必须返回错误而不是"猜一个默认值"。宁可让调用方看到 502，也不要给出错价。

## 8. 为什么是 Rust

- 与主系统同语言，错误处理、金额整数、日志习惯可以复用；
- 单二进制部署，无运行时依赖，Windows/Linux 都能直接跑；
- axum + tokio 的并发模型足够应付"一个门店几十个开单终端"的量级（实测镜像刷新 <1s，取价 <1ms）。

不引入数据库：镜像就是一份 JSON，进程启动时读、刷新时原子写，足够。
