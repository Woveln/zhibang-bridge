# 智邦接入网关（zhibang-bridge）

把智邦 ERP 的 **OpenAPI** 与**逆向出来的 Web 接口**收敛成一个独立的本地进程。销售开单系统（`erp-sales-ordering`）只与本进程对话，不再直接访问智邦。

```
┌──────────────────┐   HTTP    ┌──────────────────┐  HTTP   ┌─────────────┐
│  销售开单系统      │ ────────▶ │  zhibang-bridge  │ ──────▶ │  智邦 ERP    │
│  (Rust/Axum)     │  127.0.0.1│  本进程           │  Cookie │ 192.168.x.x │
└──────────────────┘           └──────────────────┘  Token  └─────────────┘
```

## 为什么需要它

| 问题 | 智邦现状 | 本进程的解法 |
| --- | --- | --- |
| 按客户取价 | 价格方案只存在于销售单据内部，OpenAPI 230 个接口里没有价格方案端点 | 用 Web 会话抓方案详情页，落本地镜像，提供 `/v1/price-schemes/lookup` |
| 会话维护 | 登录有验证码、会话绑定框架、OpenAPI token 不能当网页会话 | 纯后端登录协议 + 失效自动重登 |
| 接口易变 | 字段随实例版本和自定义字段变化 | 转发层保持透明，逆向结论集中写进文档，主系统只依赖稳定契约 |
| 重复读取 | 商品/客户档案变化慢但读得多 | TTL 缓存 + 价格方案定时同步 |
| 排障 | 出问题只能翻智邦页面 | 每个请求都有可读日志、请求耗时、上游耗时、缓存命中 |

## 能力

1. **OpenAPI 转发**：`ANY /v1/openapi/{path}` → `{base}/webapi/v3/{path}`，自动注入 `ZBAPI-Token`，token 失效自动刷新并重试一次。
2. **移动端转发**：`ANY /v1/mobile/{path}` → `{base}/sysa/mobilephone/{path}`，把请求体里的 `session` 换成网关维护的会话，失效自动重登。
   调用方自带 `ZBAPI-Token`（OpenAPI）或非空 `session`（移动端）时按调用方身份转发，网关不覆盖、不代换身份，
   响应头 `x-bridge-identity: caller|gateway` 标明本次用的是谁。
3. **逆向接口本地实现**：价格方案列表/详情/按客户+商品+单位取价；方案镜像定时刷新、落盘、重启即用。
   合同明细业务类型（4102）等自定义字段经老版「合同修改」页补写（OpenAPI 会静默忽略）。
4. **会话管理**：Web 账号密码登录（无验证码依赖）、Cookie 复用、失效自动重登；状态可查。
5. **缓存**：转发层按路径前缀做 TTL 缓存；价格方案走整包镜像。
6. **可读日志**：登录、刷新、转发、失败都有结构化日志（可切 JSON）。

## 快速开始

```bash
cp .env.example .env          # 填入智邦地址与账号
set -a && . ./.env && set +a
cargo run --release
```

启动后：

```bash
curl -s localhost:8099/healthz | jq
curl -s -X POST localhost:8099/v1/price-schemes/refresh | jq
curl -s 'localhost:8099/v1/price-schemes/lookup?customer_id=4787&product_id=2139&unit_id=368' | jq
```

## Docker

打 `v*` 标签时 GitHub Actions 构建镜像并推到 GHCR。底座是 `scratch`：只有一个 musl 静态二进制，
没有 shell / libc / 包管理器，镜像约 9 MB，**公开可直接拉取**：

```bash
docker pull ghcr.io/woveln/zhibang-bridge:latest
cp .env.example .env && $EDITOR .env
docker compose -f deploy/docker-compose.yml up -d
```

镜像标签、卷、优雅退出、国内加速等细节见 [docs/OPERATIONS.md](docs/OPERATIONS.md)。

## 接口一览

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | `/healthz` | 健康、版本、会话状态、镜像状态 |
| GET | `/v1/session` | 会话状态（阶段、登录时间、失败原因） |
| POST | `/v1/session/login` | 强制重新登录 |
| GET | `/v1/price-schemes` | 镜像里的方案列表（客户、商品数、有效期） |
| GET | `/v1/price-schemes/{id}` | 单个方案详情（含商品行与单位） |
| GET | `/v1/price-schemes/lookup` | 按 `customer_id`+`product_id`+`unit_id` 取价 |
| POST | `/v1/price-schemes/refresh` | 立即刷新镜像 |
| POST | `/v1/contracts/{ord}/detail-fields` | 经老版「合同修改」页补写合同明细业务类型（4102） |
| GET | `/v1/customers/{customer_id}/shipping-addresses` | 客户收货地址列表，需 `ZB_SHIPPING_ADDRESSES_ENABLED=1` 和 Bearer 鉴权，见 [只读验收](docs/SHIPPING-ADDRESSES.md) |
| GET | `/v1/contracts/{ord}/shipping-address` | 合同收货地址快照（仅离线模拟器验证，真实进程禁用） |
| PUT | `/v1/contracts/{ord}/shipping-address` | 设置合同收货地址（仅离线模拟器验证，真实进程强制拒写） |
| GET | `/v1/fields/{dbname}/options` | 读合同添加页，返回自定义字段下拉选项（TTL + `refresh=1`） |
| GET | `/v1/logistics-companies` | 实时物流公司列表（TTL + `refresh=1`、`enabled_only=1`） |
| ANY | `/v1/openapi/{path}` | 原样转发到智邦 `/webapi/v3/{path}`（注入 `ZBAPI-Token`） |
| ANY | `/v1/mobile/{path}` | 原样转发到智邦 `/sysa/mobilephone/{path}`（注入 body `session`） |
| GET | `/v1/raw?path=/SYSN/...` | 原样返回 Web 页面（只用于逆向排障） |

兼容别名：`ANY /webapi/v3/{path}` 与 `/v1/openapi/{path}` 等价，`ANY /sysa/mobilephone/{path}` 与 `/v1/mobile/{path}` 等价——
把主系统的智邦地址直接指向网关即可，原有路径不用改。

响应统一为 `{"ok":true,...}`；错误为 `{"ok":false,"error":{"code","message","hint"}}`。字段与示例见 [docs/API.md](docs/API.md)。

## 配置

全部来自环境变量（前缀 `ZB_`），详见 [.env.example](.env.example) 与 [docs/OPERATIONS.md](docs/OPERATIONS.md)。

| 变量 | 必填 | 默认 | 说明 |
| --- | --- | --- | --- |
| `ZB_BASE_URL` | 是 | — | 智邦实例根地址，如 `http://192.168.2.49:2022` |
| `ZB_WEB_USER` / `ZB_WEB_PASSWORD` | 是 | — | 逆向接口使用的 Web 账号（建议专用只读账号） |
| `ZB_SAVE_USER` / `ZB_SAVE_PASSWORD` | 否 | — | 有合同修改权限的 UI 账号；配置后才能补写合同明细自定义字段，支持 `ZB_SAVE_PASSWORD_FILE` |
| `ZB_API_USER` / `ZB_API_PASSWORD` | 否 | — | OpenAPI 转发账号；**不配也能启动**（调用方自带 `ZBAPI-Token`/`session` 照常，需要网关身份时返回 500 `config_error`）；支持 `ZB_API_USER_FILE` / `ZB_API_PASSWORD_FILE` |
| `ZB_BIND` | 否 | `127.0.0.1:8099` | 监听地址，默认只监听回环 |
| `ZB_STATE_DIR` | 否 | `./var` | 镜像与状态文件目录 |
| `ZB_SCHEME_SYNC_SECONDS` | 否 | `1800` | 方案镜像刷新间隔；`0` 表示不定时刷新 |
| `ZB_SCHEME_SCAN_MAX_ID` | 否 | `50` | 旧式 Id 扫描兼容配置；当前默认列表分页不使用此值 |
| `ZB_SCHEME_IDS` | 否 | — | 显式指定策略 Id 白名单（逗号分隔）；设置后跳过列表分页，只刷新这些详情 |
| `ZB_FORWARD_CACHE_SECONDS` | 否 | `0` | 转发缓存 TTL；`0` 关闭 |
| `ZB_FORWARD_CACHE_PATHS` | 否 | `/webapi/v3/` | 参与缓存的路径前缀（逗号分隔） |
| `ZB_FIELD_OPTIONS_TTL_SECONDS` | 否 | `300` | 字段下拉选项缓存 TTL；`0` = 每次重新抓 |
| `ZB_LOGISTICS_TTL_SECONDS` | 否 | `300` | 物流公司列表缓存 TTL；`0` = 每次重新抓 |
| `ZB_SHIPPING_ADDRESSES_ENABLED` | 否 | 关 | 收货地址开关；仅隔离回环模拟器有效，真实进程所有收货地址读取/写入均硬禁用（详见 [docs/SHIPPING-ADDRESSES.md](docs/SHIPPING-ADDRESSES.md)） |
| `ZB_SHIPPING_ADDRESS_WRITE_ENABLED` | 否 | 关 | 收货地址写入开关；真实上游硬禁用，仅隔离回环模拟器有效 |
| `ZB_ACCESS_TOKEN` | 否 | — | 设置后除 `GET /healthz` 外的接口要求 `Authorization: Bearer <token>` |
| `ZB_API_TOKEN_SECONDS` | 否 | `1800` | OpenAPI token 复用时长 |
| `ZB_HTTP_TIMEOUT_SECONDS` | 否 | `30` | 上游请求超时 |
| `ZB_LOG_FORMAT` | 否 | `text` | `json` 输出结构化日志 |

## 收货地址离线回环联调（不连真实智邦）

真实进程的收货地址读取/写入默认硬禁用；隔离联调必须显式构建带 `shipping-simulator` 特性的
二进制，并由启动参数硬校验 `ZB_BASE_URL` 指向本机回环地址：

```bash
cargo build --features shipping-simulator --locked
python3 tools/shipping-loopback/loopback.py --bridge target/debug/zhibang-bridge
# 需要常驻供本机调用方联调时：
python3 tools/shipping-loopback/loopback.py --bridge target/debug/zhibang-bridge --serve
```

自测脚本启动本机假智邦 + 隔离 bridge，验证 `healthz.features.shipping_addresses.contract_version`
（`shipping-addresses/v1`）、多客户列表、OpenAPI 创建后唯一回查得到可信 `ord`、留空跳过、
设址/幂等/冲突/提交后错误语义、五项回读、同 `ord` 并发拒绝与出站账本。合成页面夹具不代表真实
页面结构或真实写入安全；正式发布二进制不带该特性，仍恒硬禁用。

## 与主系统集成

主系统的智邦地址配置 `ZHIBANG_URL` 指向本进程（例如 `http://127.0.0.1:8099`）后：

- 原有 `/webapi/v3/*` 与 `/sysa/mobilephone/*` 调用会被透明转发（兼容别名，路径不用改）。
- 取价改为调用 `/v1/price-schemes/lookup`，拿不到方案价时回退到商品档案价（`unitPrices`）。

## 目录

```
src/
├── main.rs      启动、日志、定时刷新
├── config.rs    环境变量配置
├── crypto.rs    登录编码 + ord 掩码
├── session.rs   Web 会话与自动重登
├── upstream.rs  Web 页面读取 + OpenAPI 转发 + 转发缓存
├── schemes.rs   价格方案解析、镜像、取价
├── fields.rs    合同添加页字段下拉选项（整页缓存 + 单飞）
├── cache.rs     TTL 缓存
├── routes.rs    HTTP 接口
└── error.rs     统一错误契约
AGENTS.md     本仓库的开发约定
docs/
├── API.md                 接口契约与示例
├── SHIPPING-ADDRESSES.md  收货地址证据边界与隔离验收清单
├── ARCHITECTURE.md        模块与数据流
├── REVERSE-ENGINEERING.md 逆向记录（登录协议、方案页、经验教训）
└── OPERATIONS.md          部署、日志、排障
tools/
├── sendaddresslist-probe/ 单客户只读列表回调探测工具（独立 Cargo 工程）
└── shipping-loopback/     收货地址契约隔离回环自测/常驻入口
```

## 测试

```bash
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```

单元测试覆盖：登录编码往返、ord 掩码、`PageInitParams` 提取（含字符串内花括号）、方案页解析（合成页面）、
价格精度换算、有效期时区（含 `EffectTime` 严格解析）、移动端 session 注入、登录页识别、TTL 缓存、
refresh 原子性（collect/commit、失败保留旧镜像）、鉴权路径白名单（`/healthz` 豁免）、`config_error` 转发预检、
取价匹配（客户表包含、维度不参与）、字段选项递归解析（明细/表头/内置）、TTL 命中与 `refresh=1`、
刷新失败 `stale` 回退与无旧值 502、并发抓取单飞、收货地址多客户分页/五项回读/并发窗口与出站账本。

隔离回环自测（需先构建隔离二进制）：

```bash
cargo build --features shipping-simulator --locked
python3 tools/shipping-loopback/loopback.py --bridge target/debug/zhibang-bridge
```

## 已知限制

- 默认从客户价格策略列表完整分页取得策略 Id，再逐个读取详情；`ZB_SCHEME_SCAN_MAX_ID` 不参与默认路径。设置 `ZB_SCHEME_IDS` 时仍保留显式白名单模式并跳过列表读取，只有确认需限制刷新范围时再使用。
- 方案列表页的「启用状态（IsOpen）」目前不在详情页字段里，镜像不区分停用方案（见 docs/REVERSE-ENGINEERING.md 的待解问题）。
- 阶梯价（`LadderPrice=1`）只保留原始 `StairPriceJson`，不做阶梯计算。
- 取价只按「客户表包含该客户」匹配，**不校验 `CustomerDimension`**（维度只原样透传）。全客户、按分类等其他维度的
  方案只要客户表里有这个客户也会命中；真实页面形态待真机核验，主系统可用 `scheme_id` 复核命中来源。
- 价格为十进制字符串原样透传，同时给出 `price_e4`（万分之一元整数）方便调用方做整数运算。
