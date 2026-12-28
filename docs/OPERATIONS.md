# 运维手册

面向"把它跑起来、看着它、出问题怎么办"。

## 1. 前置条件

- 一台能访问智邦实例的机器（与开单系统同机或同网段均可）；
- 一个智邦账号，建议**专用只读账号**：只需要"查看价格方案 / 查看商品 / 查看合同"权限；
- 智邦实例的验证码已关闭，或该账号能稳定人工过验证码（见 [REVERSE-ENGINEERING.md §2.5](REVERSE-ENGINEERING.md#25-验证码开关)）；
- 出站到智邦的 HTTP 可达（无需外网）。

## 2. 构建与安装

```bash
cargo build --release
```

产物是单个二进制 `target/release/zhibang-bridge`（Linux/Windows 各自编译）。推荐目录：

```text
/opt/zhibang-bridge/
├── zhibang-bridge          # 二进制
├── .env                    # 配置（权限 600）
└── var/
    └── price-schemes.json  # 镜像，自动生成
```

首次运行会自动创建 `var/`。**不要**把 `.env` 或 `var/` 提交到仓库。

### Orca worktree（开发）

用 Orca 派 worker 开发时，仓库根的 [`orca.yaml`](../orca.yaml) 会在每个新 worktree 创建后调用
[`scripts/worktree-setup.sh`](../scripts/worktree-setup.sh)：校验 `cargo`/`rustc` 与 rustfmt/clippy、
执行 `cargo fetch --locked` 预取依赖。**默认不构建**，所以几乎不写磁盘：每个 worktree 各自一份
`target/` 约 800M，而依赖已在全机共享的 `~/.cargo/registry` 里，冷构建也只要约 15 秒，预构建不划算。

需要预热 `target/` 时（例如要立刻跑测试）显式开启，随时可手动重跑：

```bash
bash scripts/worktree-setup.sh                 # 工具链检查 + 依赖预取（默认，不构建）
BUILD=1 bash scripts/worktree-setup.sh         # 额外执行 cargo build --all-targets
bash scripts/worktree-setup.sh --build         # 同上，等价写法
bash scripts/worktree-setup.sh --initialize    # 一次性装 rustfmt/clippy 组件
```

Orca 首次打开本仓库需要一次性**信任（trust）授权**，授权前不会执行仓库内的钩子。

### Docker（可选）

镜像在**打标签**时由 GitHub Actions 构建，底座是 `scratch`——镜像里只有一个 musl 静态二进制和一个空的状态目录，
没有 shell、没有 libc、没有包管理器。**镜像公开**，拉取不需要登录任何账号：

```bash
# 发版：标签必须与 Cargo.toml 的 version 一致，否则 CI 直接失败
git tag -a v2.0.1 -m "zhibang-bridge 2.0.1" && git push origin v2.0.1

docker pull ghcr.io/woveln/zhibang-bridge:2.0.1
```

- 平台：`linux/amd64`（部署机是 x86_64；要 arm64 再在 workflow 里加回来）；
- 标签：`2.0.1`、`2.0`、`2`、`latest`；手动触发的校验构建额外产 `sha-<短提交>`，正式发版不产；
- 体积约 9 MB，一次拉取几十秒。

容器内已固定 `ZB_BIND=0.0.0.0:8099`、`ZB_STATE_DIR=/var/lib/zhibang-bridge`（uid 10001 可写），
价格方案镜像落在卷里，容器重建不丢。示例见 [deploy/docker-compose.yml](../deploy/docker-compose.yml)：

```bash
cp .env.example .env
docker compose -f deploy/docker-compose.yml up -d
curl -s localhost:8099/healthz | jq
```

`docker stop` 发 SIGTERM，进程优雅退出（compose 里 `stop_grace_period: 30s`）；端口默认只绑
`127.0.0.1:8099`，要暴露给同网段开单系统时改 `ports:`。

**排障注意**：scratch 里没有 shell，`docker exec sh` 会失败。看状态只用两样东西——
`docker logs -f zhibang-bridge` 和 `curl localhost:8099/healthz`；`HEALTHCHECK` 由二进制自带的
`--healthcheck` 子命令完成（连本机 `/healthz`，200 才算健康）。

国内拉取慢时，可以把镜像同步一份到阿里云 ACR 个人版（免费、支持公开仓库）或腾讯云 TCR——
个人版实例有自己的域名（形如 `crpi-xxxxxxxx.cn-hangzhou.personal.cr.aliyuncs.com`），别用公共的
`registry.cn-hangzhou.aliyuncs.com`。镜像不带 attestation（provenance/SBOM），因为 ACR 不认
`application/vnd.oci.empty.v1+json` 这种清单，带了会同步失败。
在仓库 **Settings → Variables** 设 `MIRROR_IMAGE`（例：`registry.cn-hangzhou.aliyuncs.com/<命名空间>/zhibang-bridge`），
**Secrets** 设 `MIRROR_USERNAME` / `MIRROR_PASSWORD`（该仓库的访问令牌，需要推送权限）。
配好后每次发版会用 `docker buildx imagetools create` 把每个标签复制过去（不重新构建，digest 不变）；不配则整步跳过。

## 3. 配置

全部来自环境变量（前缀 `ZB_`），也可以写进 `.env` 后由 systemd `EnvironmentFile` 注入。

| 变量 | 必填 | 默认 | 说明 |
| --- | --- | --- | --- |
| `ZB_BASE_URL` | 是 | — | 智邦根地址，如 `http://192.168.2.49:2022`，不能带路径 |
| `ZB_WEB_USER` | 是 | — | 逆向接口账号 |
| `ZB_WEB_PASSWORD` | 是 | — | 口令；也可用 `ZB_WEB_PASSWORD_FILE` 指向文件 |
| `ZB_API_USER` | 否 | — | OpenAPI 账号（网关身份转发用），支持 `ZB_API_USER_FILE`。**不配也能启动**：调用方自带 `ZBAPI-Token`/`session` 的转发照常可用；需要网关身份时返回 `500 config_error` |
| `ZB_API_PASSWORD` | 否 | — | 同上，支持 `ZB_API_PASSWORD_FILE`；空白值视为未配置 |
| `ZB_BIND` | 否 | `127.0.0.1:8099` | 监听地址；默认只回环 |
| `ZB_STATE_DIR` | 否 | `./var` | 镜像目录 |
| `ZB_HTTP_TIMEOUT_SECONDS` | 否 | `30` | 单次上游请求超时 |
| `ZB_SCHEME_SYNC_SECONDS` | 否 | `1800` | 镜像刷新间隔；`0` = 只在启动/手动刷新 |
| `ZB_SCHEME_SCAN_MAX_ID` | 否 | `50` | 旧式 Id 扫描兼容配置；当前默认列表分页不使用此值 |
| `ZB_SCHEME_IDS` | 否 | — | 显式策略 Id 白名单；设置后跳过列表分页，只读取这些详情 |
| `ZB_FORWARD_CACHE_SECONDS` | 否 | `0` | 转发 GET 缓存 TTL；`0` 关闭 |
| `ZB_FORWARD_CACHE_PATHS` | 否 | `/webapi/v3/` | 参与缓存的路径前缀（逗号分隔） |
| `ZB_FIELD_OPTIONS_TTL_SECONDS` | 否 | `300` | 字段下拉选项（合同添加页整页）缓存 TTL；`0` = 每次重新抓 |
| `ZB_LOGISTICS_TTL_SECONDS` | 否 | `300` | 物流公司列表（设置物流公司页 + `?jax=zb` 回调）缓存 TTL；`0` = 每次重新抓 |
| `ZB_ACCESS_TOKEN` | 否 | — | 设置后除 `GET /healthz` 外所有接口要求 `Authorization: Bearer` |
| `ZB_SHIPPING_LIST_TOKEN_FILE` | 否 | — | 受限 0400/0600 普通文件，单行非空令牌。仅给客户收货地址列表 GET 使用，不启用其他接口鉴权；设置 `ZB_ACCESS_TOKEN` 时列表采用全局令牌 |
| `ZB_SHIPPING_ADDRESS_MODIFY_ENABLED` | 否 | `0` | 新合同 Modify 表单收货地址提交 API 的独立显式门禁；还需既有地址列表/合同读取/地址写入门禁、全局 `ZB_ACCESS_TOKEN` 与合同写入账号；模拟器禁止启用。部署前核对设计稿的结构、通知与单次真实 E2E 边界 |
| `ZB_API_TOKEN_SECONDS` | 否 | `1800` | OpenAPI token 复用时长（到期主动续） |
| `ZB_LOG_FORMAT` | 否 | `text` | `json` 输出结构化日志 |
| `RUST_LOG` | 否 | `info,zhibang_bridge=debug` | 日志级别 |

默认刷新会先读取客户价格策略列表的所有分页，再逐个读取详情。设置 `ZB_SCHEME_IDS` 会保留显式白名单行为并跳过列表分页，适用于刻意限制镜像范围的部署。`ZB_SCHEME_SCAN_MAX_ID` 只为旧配置兼容保留，不影响默认列表分页。

## 4. 启动

### Linux（systemd）

`/etc/systemd/system/zhibang-bridge.service`：

```ini
[Unit]
Description=Zhibang ERP bridge
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=zhibang
WorkingDirectory=/opt/zhibang-bridge
EnvironmentFile=/opt/zhibang-bridge/.env
ExecStart=/opt/zhibang-bridge/zhibang-bridge
Restart=always
RestartSec=5
# 只读根文件系统 + 只允许写 var/
ProtectSystem=strict
ReadWritePaths=/opt/zhibang-bridge/var
NoNewPrivileges=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now zhibang-bridge
journalctl -u zhibang-bridge -f
```

### Windows

没有服务封装时，用 NSSM 或任务计划程序（"开机启动 + 失败重启"）：

```powershell
nssm install ZhibangBridge "C:\zhibang-bridge\zhibang-bridge.exe"
nssm set ZhibangBridge AppDirectory "C:\zhibang-bridge"
nssm set ZhibangBridge AppEnvironmentExtra ZB_BASE_URL=http://192.168.2.49:2022
nssm start ZhibangBridge
```

口令建议放 `ZB_WEB_PASSWORD_FILE`，避免出现在服务参数或进程环境里（Windows 上进程环境对同机管理员可见）。

## 5. 健康检查与监控

```bash
curl -fsS localhost:8099/healthz
```

`/healthz` **不需要 Bearer**：设了 `ZB_ACCESS_TOKEN` 也照常访问，方便探针与监控；其它路径仍按
鉴权规则处理（`/healthz/`、`/healthzfoo` 之类未注册路径不享受豁免）。

建议监控三件事：

| 指标 | 取自 | 告警条件 |
| --- | --- | --- |
| 进程存活 | HTTP 200 | 连续 3 次失败 |
| 会话状态 | `session.phase` | 持续 `failed`（不是 `expired`，后者会自动恢复） |
| 镜像新鲜度 | `now - price_schemes.refreshed_at` | 超过 `2 × ZB_SCHEME_SYNC_SECONDS`（镜像已冻结，通常是刷新一直失败；`last_error` 用于定位原因） |

`price_schemes.count = 0` 通常意味着：还没刷新完（启动后几秒）、账号没有方案查看权限，或方案 Id 配错。

## 6. 日志

默认单行文本，`ZB_LOG_FORMAT=json` 时输出结构化 JSON（便于采集）。

日志的 `target` 就是模块名，可按它过滤：

| target | 内容 |
| --- | --- |
| `bridge` | 启动、路由表、退出 |
| `session` | 登录成功（含耗时）、失效、失败原因 |
| `mirror` | 镜像刷新：scanned/parsed/schemes/skipped/failures/duration_ms；失败时有一行 `价格方案刷新失败，保留旧镜像` |
| `http` | 每次转发的 method/path/status/upstream_ms/total_ms/cached/bytes |
| `openapi` | token 刷新 |
| `fields` | 合同添加页字段选项解析成功（bytes/dropdowns） |
| `contract_logistics_skip` | 合同明细物流公司列被跳过但整单保存成功时的固定 `reason` 枚举；不含业务值或原始键名。默认 `info` 级别可见，也可用 `RUST_LOG=contract_logistics_skip=warn` 单独启用 |
| `logistics` | 物流公司列表解析成功（count/enabled）、重要指数非数字告警、回显页号不一致 |
| `zhibang_bridge::singleflight` | 通用单飞缓存（这些事件没有显式 `target`，按模块路径输出；`scope` 区分「字段选项」「物流公司列表」）：TTL 命中、抓取成功/失败、返回 stale |

典型正常输出：

```text
INFO bridge:  智邦接入网关已启动 version=0.1.0 bind=127.0.0.1:8099 base_url=http://192.168.2.49:2022 account=邓伊*** openapi_identity=true cache_ttl_s=0
INFO session: 智邦会话登录成功 account=邓伊*** elapsed_ms=357
INFO mirror:  价格方案镜像刷新完成 scanned=5 parsed=5 schemes=5 skipped=0 failures=0 duration_ms=946 reason=startup
INFO http:    转发完成 method=POST path=/sysa/mobilephone/... status=200 upstream_ms=120 total_ms=121 cached=false bytes=8421
```

启动行的 `openapi_identity` 表示网关是否配了 OpenAPI 账号；为 `false` 时，不带调用方身份的转发
会直接返回 `config_error`（见排障）。

日志里**不会**出现口令、Cookie、token 原文；账号只显示前两个字加 `***`。

## 7. 排障

| 症状 | 先看 | 处理 |
| --- | --- | --- |
| 启动即退出，报"缺少环境变量" | 日志首行 | 补 `.env`；注意 systemd 不会自动读工作目录的 `.env` |
| `session.phase=failed`，message 含"账号或密码" | `/healthz` | 核对账号；确认验证码已关；注意锁定 5 次/10 分钟 |
| `session.phase=failed`，message 含"登录页" | `/healthz` | 编码协议可能随升级变了，按 RE 文档回归 |
| 取价一直 `found=false` | `/v1/price-schemes` | 确认方案里有这个客户和商品；单位 Id 是否匹配（不做换算） |
| `effective_now=false` | `lookup` 返回 | 方案过期/未生效；这是数据问题不是网关问题 |
| 镜像 `count` 少于智邦列表页 | `/healthz` 与日志 | 确认默认分页读取是否失败；若配置了 `ZB_SCHEME_IDS`，核实白名单是否完整 |
| `last_error` 含"解析" | 日志 | 页面结构变了，按 RE 文档 §3.3 修解析器 |
| 刷新 502，message 含"保留旧镜像" | 日志里失败样例 | 按样例里的方案 Id 用 `/v1/raw` 抓那一页核对；修复前镜像保持旧数据、`refreshed_at` 不前进 |
| 刷新 502，message 含"没有解析到任何价格方案" | `/healthz` 与日志 | 核对列表权限、详情权限和白名单配置；不要清空镜像 |
| 启动日志 `openapi_identity=false` 或 500 `config_error` | `.env` | 补 `ZB_API_USER`/`ZB_API_PASSWORD`（或 `*_FILE`）后重启；也可让调用方自带身份转发 |
| 500 `config_error`，但配置看着没问题 | 环境变量 | 检查是否空白值、是否写成了字面量 `unset`；`*_FILE` 内容是否为空 |
| 转发 502 且 message 含"登录页" | `/v1/raw` | Web Cookie 失效但重登失败；先手动 `POST /v1/session/login` |
| 转发 502 且 message 含"token" | 日志 | OpenAPI 账号权限不足（完全没配账号是 500 `config_error`，不是 502） |
| 移动端返回"需要登录" | 日志 | 理论上会自动重试；连续出现说明 token 一拿到就失效（账号被踢） |

应急手段：

- `POST /v1/session/login` —— 强制重登，不重启；
- `POST /v1/price-schemes/refresh` —— 强制刷新镜像；
- 删除 `var/price-schemes.json` 后重启 —— 从空镜像重建（取价会暂时 `found=false`）。

## 8. 安全

- **默认只监听回环**。要跨机访问时，先设 `ZB_ACCESS_TOKEN`，再改 `ZB_BIND`，并用防火墙限制来源网段；
- 智邦账号用**专用只读账号**，不要复用管理员或真人账号（审计日志里能区分）；
- 口令用 `*_FILE` 或 systemd `EnvironmentFile`（权限 600），不要写进命令行参数（`ps` 可见）；
- 网关不做 TLS：跨机部署请放在内网，或前置反向代理终止 TLS；
- `GET /healthz` 是唯一豁免 Bearer 的路径（精确匹配），它只暴露进程/会话/镜像的聚合状态，
  不含口令、token、Cookie 原文；如果连这些元数据都不想外泄，用防火墙把 `/healthz` 限制到探针来源；
- `/v1/raw` 只允许站内路径，但仍属于排障接口，对外暴露时应关掉（或至少要求 Bearer）；
- 关闭智邦验证码会降低整台实例的登录安全性，属于业务决策；网关只记录该状态，不修改它。

## 9. 升级

1. 备份 `var/price-schemes.json`（可选，删了也能重建）；
2. 停服务 → 替换二进制 → 起服务；
3. 看三行日志：登录成功、镜像刷新完成、路由表；
4. 按 [REVERSE-ENGINEERING.md §8](REVERSE-ENGINEERING.md#8-升级后回归清单) 跑一遍回归。

镜像文件格式向后兼容：反序列化失败会自动从空镜像开始，不会阻止启动。

## 10. 性能参考

实测（生产实例，单核）：

| 操作 | 耗时 |
| --- | --- |
| 登录（含两步 POST） | 0.3–9.4s（首次含 TLS 握手/网络抖动） |
| 刷新 5 个方案（串行） | 0.9–10s |
| 取价（纯内存） | <1ms |
| 转发一次移动端请求 | 100–300ms（取决于智邦） |

串行刷新是刻意的：并发抓 5 个页面并不会快多少，但会给生产 ERP 增加瞬时压力。

### 隔离模拟器的收货地址状态

`ZB_STATE_DIR` 默认 `./var`。Compose 使用 `zhibang-state` 持久卷挂载 `/var/lib/zhibang-bridge`。仅隔离模拟器在其下创建 `shipping-writes-v1`，正式进程的设址仍硬禁用。每个上游 origin 和合同共享一个稳定的 `.lock` 文件，待核对提交另有 `.pending`。锁文件长期存在，文件存在不表示仍被锁定。保护目录仅允许受信进程访问，禁止运行中清理、替换目录或锁文件。

只支持同机、同一实际目录、支持独占文件锁与目录同步的本地存储。不要依赖 NFS、跨机卷或不同目录协调。模拟器启动脚本每次新建临时目录和假上游，复验重启须保留二者，仅重启 Bridge。目录不可写、锁失败或记录异常时检查挂载、权限、空间及日志，保留原始状态，仅通过 GET 核对。不能确认时停止写入并人工核查，不得删除标记或改用新目录重发。摘要校验用于发现意外损坏，不能防范有目录写权限者篡改。

### 多实例

价格方案方面，当前版本每个实例独立刷新、独立缓存，不共享镜像。两个实例同时跑不会有正确性问题
（智邦侧只是多几次只读 GET），但会出现"两个实例价格快照时间不同"。
需要严格一致时，只跑一个实例，或把 `/v1/price-schemes/lookup` 收敛到同一个实例。

## 受限只读候选

`cargo build --offline --locked --features shipping-readonly` 构建一次性工具。`--shipping-readonly` 默认只查列表，使用 `ZB_BASE_URL`、保存身份 `ZB_SAVE_USER` 和 `ZB_SAVE_PASSWORD`，`ZB_SAMPLE_CUSTOMERS` 为两个不同正整数，按首客、空客顺序逗号分隔。通过标准输入管道提供独立核准的 JSON 样本，禁止从本次响应生成期望值。`customers` 为同序两个数字，`rows` 为两个对象，每项包含字符串 `key` 和 `snapshot`，后者的 `recipient/mobile/phone/address/postal_code` 均为非空字符串。首客逐键比对五项，次客必须为空。详情阶段另需样本数字 `contract` 和字符串 `selected`，分别等于 `ZB_SAMPLE_CONTRACT` 指定的合同及选中行键。

仅加 `--contract-loopback` 且上游为回环地址时，列表通过后才读取合同详情，核实返回主键、首客和选中行。锁与释放未证，禁止用于现场。无副作用验证使用 `python3 -B tools/shipping-loopback/readonly.py target/debug/zhibang-bridge`，只访问合成回环。

如次客有独立样本，提供与 `rows` 元素同形的 `second_rows` 数组，省略时仍要求次客为空。两客行键不得重复。该候选只读取选择页，管理页另用离线核验工具，详见 [双客复核](SHIPPING-ADDRESSES.md)。

冷启动单页正常共 6 次请求（登录两步、两客各 GET 壳和 POST 列表回调），含回环详情共 7 次。每个只读请求遇登录失效最多重登并重试一次。首客回调一次 401 后恢复，增加两步重登和一次回调，共 9 次。该回调连续两次 401 则第 7 次后失败，次客及详情均不访问。以上场景保存均为零。分页、其他请求失效或登录失败会改变总数，不能把 6 当作硬上限。

不监听、不启动同步。新建内存会话，不读写既有会话、镜像或状态目录，不落盘样本。仅输出行数、布尔值或固定错误。配置的凭据文件只读，勿将样本放进命令行或日志。
