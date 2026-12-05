# AGENTS.md

面向在本仓库工作的自动化代理和开发者。先读本文件和 [README.md](README.md)。

## 这个项目是什么

`zhibang-bridge` 是智邦 ERP 的**接入网关**：把智邦公开的 OpenAPI 和我们逆向出来的 Web 接口
收敛成一个本地进程，供 `erp-sales-ordering`（销售开单系统）调用。

- 它不是业务系统：不存订单、不做审批、不做单位换算、不算阶梯价。
- 它是**唯一**允许直接访问智邦的进程。主系统只与它对话。
- 它的输出是契约：`/v1/*` 的字段一旦发布就只增不改（见 [docs/API.md](docs/API.md)）。

## 常用命令

```bash
cargo fmt --check                 # 格式
cargo test                        # 单元测试
cargo clippy --all-targets -- -D warnings
cargo build --release             # 单二进制产物
```

联调（需要能访问智邦实例）：

```bash
cp .env.example .env && $EDITOR .env
set -a && . ./.env && set +a
cargo run
curl -s localhost:8099/healthz | jq
```

提交前至少跑 `cargo fmt --check`、`cargo test`、`cargo clippy --all-targets -- -D warnings`。

发版（Docker 镜像只在打标签时构建）：

```bash
git tag -a v0.2.0 -m "..."     # 标签必须等于 Cargo.toml 的 version，否则 CI 失败
git push origin v0.2.0          # 触发 fmt/clippy/test → 构建 amd64+arm64 → 推 GHCR
```

托管：`origin` = [github.com/Woveln/zhibang-bridge](https://github.com/Woveln/zhibang-bridge)（私有）；
原 Forgejo（`forgejo` 远端）保留为备份。镜像 `ghcr.io/woveln/zhibang-bridge`，详见 [docs/OPERATIONS.md](docs/OPERATIONS.md)。

## 代码地图

| 文件 | 职责 |
| --- | --- |
| `src/main.rs` | 装配、日志、定时刷新、优雅退出 |
| `src/config.rs` | 环境变量 → 配置；凭据支持 `*_FILE` |
| `src/crypto.rs` | 登录表单编码（base64 + 换位 + 盐）与 `ord` 掩码 |
| `src/session.rs` | Web 会话：登录、Cookie 缓存、失效标记 |
| `src/upstream.rs` | 出站请求：Web 页面、OpenAPI 转发、移动端转发、TTL 缓存 |
| `src/schemes.rs` | 价格方案解析、镜像落盘、取价、同步 |
| `src/cache.rs` | 极简 TTL 缓存 |
| `src/routes.rs` | HTTP 路由、Bearer 中间件、错误映射 |
| `src/error.rs` | `ApiError` → `{"ok":false,"error":{...}}` |

文档：

- [docs/API.md](docs/API.md)：对外契约，**改接口必须同步改这里**；
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)：模块、数据流、失败语义、如何新增逆向接口；
- [docs/REVERSE-ENGINEERING.md](docs/REVERSE-ENGINEERING.md)：登录协议、方案页结构、字段映射、坑；
- [docs/OPERATIONS.md](docs/OPERATIONS.md)：部署、配置、日志、排障、安全。

## 修改约定

1. **错误必须显式**。解析失败返回 `upstream_error`，不要猜默认值、不要返回空数组冒充成功。
2. **金额不用浮点**。内部用整数（分或万分之一元），对外字符串原样透传并额外给 `price_e4`。
3. **凭据永不落盘、永不进日志**。口令只从环境变量或 `*_FILE` 读；日志里的账号必须打码。
4. **写操作不自动重试**。智邦写接口没有幂等键，重试会产生重复单据。只对读请求和"token 失效"重试一次。
5. **解析按列名，不按下标**。智邦的自定义字段会增删，`headers[].dbname` 才是稳定标识。
6. **新接口要三件套**：实现 + 单测（含"结构变化必须报错"）+ 文档（API/RE 两处）。
7. **不新增依赖**，除非确有必要并在 PR/提交说明里写清理由。
8. **不动主系统**。`erp-sales-ordering` 的改造是另一个仓库的事，这里只保证契约稳定。

## 逆向工作守则

- 只读。不要在生产实例上做写入式验证（改价、建单、删数据），需要写入时先在测试实例复现。
- 不要用真人账号做自动化；用专用账号，避免审计日志里出现"某人凌晨在抓价格"。
- 调试编码时先用错误账号确认响应形态，避免触发实例的登录失败锁定（默认 5 次/10 分钟）。
- 任何新发现的页面结构、参数、判据，**当天**写进 `docs/REVERSE-ENGINEERING.md`，不要留在脑子里。
- 升级智邦后按 [回归清单](docs/REVERSE-ENGINEERING.md#8-升级后回归清单) 逐项验证。

## 测试要求

- 纯函数（编码、掩码、解析、有效期判断、session 注入）必须有单测；
- 页面解析用**合成页面**做固件，不要把生产页面整页贴进仓库（含客户名、价格等业务数据）；
- 网络相关逻辑不写集成测试，用 `/v1/raw` + 真机冒烟代替，冒烟结论写进提交说明。

## 与主系统的边界

| 主系统关心 | 网关负责 | 主系统负责 |
| --- | --- | --- |
| 价格 | 按客户+商品+单位给方案价 | 决定未命中时是否回退档案价、是否允许零价 |
| 会话 | 自动登录、自动重登 | 什么都不做（不再持有智邦会话） |
| 单位 | 透传单位 Id 与名称 | 单位换算、默认单位选择 |
| 客户/商品档案 | 原样转发 | 缓存策略、字段映射 |
| 合同写入 | 原样转发 | 幂等、回查、失败补偿 |
