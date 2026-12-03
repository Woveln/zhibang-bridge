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

## 3. 配置

全部来自环境变量（前缀 `ZB_`），也可以写进 `.env` 后由 systemd `EnvironmentFile` 注入。

| 变量 | 必填 | 默认 | 说明 |
| --- | --- | --- | --- |
| `ZB_BASE_URL` | 是 | — | 智邦根地址，如 `http://192.168.2.49:2022`，不能带路径 |
| `ZB_WEB_USER` | 是 | — | 逆向接口账号 |
| `ZB_WEB_PASSWORD` | 是 | — | 口令；也可用 `ZB_WEB_PASSWORD_FILE` 指向文件 |
| `ZB_API_USER` | 否 | `unset` | OpenAPI 账号（转发用）；不配则转发接口报错 |
| `ZB_API_PASSWORD` | 否 | `unset` | 同上，支持 `ZB_API_PASSWORD_FILE` |
| `ZB_BIND` | 否 | `127.0.0.1:8099` | 监听地址；默认只回环 |
| `ZB_STATE_DIR` | 否 | `./var` | 镜像目录 |
| `ZB_HTTP_TIMEOUT_SECONDS` | 否 | `30` | 单次上游请求超时 |
| `ZB_SCHEME_SYNC_SECONDS` | 否 | `1800` | 镜像刷新间隔；`0` = 只在启动/手动刷新 |
| `ZB_SCHEME_SCAN_MAX_ID` | 否 | `50` | 枚举方案 Id 上限 |
| `ZB_SCHEME_IDS` | 否 | — | 显式方案 Id 列表，配置后不枚举 |
| `ZB_FORWARD_CACHE_SECONDS` | 否 | `0` | 转发 GET 缓存 TTL；`0` 关闭 |
| `ZB_FORWARD_CACHE_PATHS` | 否 | `/webapi/v3/` | 参与缓存的路径前缀（逗号分隔） |
| `ZB_ACCESS_TOKEN` | 否 | — | 设置后所有接口要求 `Authorization: Bearer` |
| `ZB_API_TOKEN_SECONDS` | 否 | `1800` | OpenAPI token 复用时长（到期主动续） |
| `ZB_LOG_FORMAT` | 否 | `text` | `json` 输出结构化日志 |
| `RUST_LOG` | 否 | `info,zhibang_bridge=debug` | 日志级别 |

建议：生产用 `ZB_SCHEME_IDS` 固定方案 Id（从智邦列表页抄），可把每次刷新的请求数从 N 降到实际方案数。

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

建议监控三件事：

| 指标 | 取自 | 告警条件 |
| --- | --- | --- |
| 进程存活 | HTTP 200 | 连续 3 次失败 |
| 会话状态 | `session.phase` | 持续 `failed`（不是 `expired`，后者会自动恢复） |
| 镜像新鲜度 | `now - price_schemes.refreshed_at` | 超过 `2 × ZB_SCHEME_SYNC_SECONDS` 且 `last_error` 非空 |

`price_schemes.count = 0` 通常意味着：还没刷新完（启动后几秒）、账号没有方案查看权限，或方案 Id 配错。

## 6. 日志

默认单行文本，`ZB_LOG_FORMAT=json` 时输出结构化 JSON（便于采集）。

日志的 `target` 就是模块名，可按它过滤：

| target | 内容 |
| --- | --- |
| `bridge` | 启动、路由表、退出 |
| `session` | 登录成功（含耗时）、失效、失败原因 |
| `mirror` | 镜像刷新：scanned/schemes/skipped/failures/duration_ms |
| `http` | 每次转发的 method/path/status/upstream_ms/total_ms/cached/bytes |
| `openapi` | token 刷新 |

典型正常输出：

```text
INFO session: 智邦会话登录成功 account=邓伊*** elapsed_ms=357
INFO mirror:  价格方案镜像刷新完成 scanned=5 schemes=5 skipped=0 failures=0 duration_ms=946 reason=startup
INFO http:    转发完成 method=POST path=/sysa/mobilephone/... status=200 upstream_ms=120 total_ms=121 cached=false bytes=8421
```

日志里**不会**出现口令、Cookie、token 原文；账号只显示前两个字加 `***`。

## 7. 排障

| 症状 | 先看 | 处理 |
| --- | --- | --- |
| 启动即退出，报"缺少环境变量" | 日志首行 | 补 `.env`；注意 systemd 不会自动读工作目录的 `.env` |
| `session.phase=failed`，message 含"账号或密码" | `/healthz` | 核对账号；确认验证码已关；注意锁定 5 次/10 分钟 |
| `session.phase=failed`，message 含"登录页" | `/healthz` | 编码协议可能随升级变了，按 RE 文档回归 |
| 取价一直 `found=false` | `/v1/price-schemes` | 确认方案里有这个客户和商品；单位 Id 是否匹配（不做换算） |
| `effective_now=false` | `lookup` 返回 | 方案过期/未生效；这是数据问题不是网关问题 |
| 镜像 `count` 少于智邦列表页 | `ZB_SCHEME_IDS` / `SCAN_MAX_ID` | Id 稀疏时显式指定 |
| `last_error` 含"解析" | 日志 | 页面结构变了，按 RE 文档 §3.3 修解析器 |
| 转发 502 且 message 含"登录页" | `/v1/raw` | Web Cookie 失效但重登失败；先手动 `POST /v1/session/login` |
| 转发 502 且 message 含"token" | 日志 | OpenAPI 账号没配或没权限 |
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

### 多实例

当前版本每个实例独立刷新、独立缓存，不共享镜像。两个实例同时跑不会有正确性问题
（智邦侧只是多几次只读 GET），但会出现"两个实例价格快照时间不同"。
需要严格一致时，只跑一个实例，或把 `/v1/price-schemes/lookup` 收敛到同一个实例。
