# AGENTS.md

你正在一个从 `main` 切出的 Orca worktree 里为 **zhibang-bridge** 工作。这是一个 Rust/Axum
编写的**智邦 ERP 接入网关**：把智邦公开的 OpenAPI 和逆向得到的 Web 接口收敛成一个本地进程，
供 `erp-sales-ordering`（销售开单系统，另一个仓库）调用。默认分支是 `main`，对外契约见
[docs/API.md](docs/API.md)。它不是业务系统：不存订单、不做审批、不做单位换算、不算阶梯价；
它是**唯一**允许直接访问智邦的进程，`/v1/*` 的字段一旦发布只增不改。

## 唯一调用方与精简边界

当前唯一正式调用方是 `Woveln/erp-sales-ordering`。精简代码时以销售端实际调用面和本仓库回环测试为准，不把“当前只有一个调用方”当成可以直接删除已发布 API 的依据。

销售端依赖健康与会话、客户/商品/合同移动端转发、合同 OpenAPI 转发、字段选项、物流公司、价格方案镜像、合同地址读取与提交账本、明细字段写入、完成提交、地址观察和 `/v1/raw` 排障读取。已发布的兼容别名 `/webapi/v3/*` 与 `/sysa/mobilephone/*` 暂保留，避免旧配置和诊断脚本中断。

允许优先删除未被路由、测试、文档或部署脚本引用的死代码，或把重复兼容 handler 收敛到同一实现。删除公开路由前必须先增加弃用说明或迁移方案，并证明销售端无调用、回环和全量测试通过。

两个仓库保持独立仓库和独立版本。跨仓联调通过固定 Bridge tag/commit 完成，必要时提供联调脚本或版本矩阵，不直接把 Bridge 作为销售端子目录复制进去。

## Worktree 初始化

仓库根的 [`orca.yaml`](orca.yaml) 定义 Orca 钩子，实际逻辑在
[`scripts/worktree-setup.sh`](scripts/worktree-setup.sh)：

- `scripts.initialize`（每台机器首次准备仓库时跑一次）→ `bash scripts/worktree-setup.sh --initialize`，
  通过 `rustup component add rustfmt clippy` 准备格式化与 lint 组件；没有 `rustup` 时只告警；
- `scripts.setup`（每次 Orca 新建 worktree 时跑）→ `bash scripts/worktree-setup.sh`，
  检查 `cargo`/`rustc` 并打印版本、检查 rustfmt/clippy、执行 `cargo fetch --locked` 预取依赖；
  **默认不构建**，不生成 `target/`。原因：每个 worktree 的 `target/` 约 800M，而冷构建只要约 15 秒，
  预构建反而把 99.9% 的 worktree 写入花在了一次性产物上。

需要预热 `target/` 时（例如要立刻跑测试）用 `BUILD=1 bash scripts/worktree-setup.sh` 或
`bash scripts/worktree-setup.sh --build`；构建失败只告警，不阻塞 worktree。脚本幂等，不碰 Docker、
不部署、不访问智邦。

**注意**：Orca 首次打开本仓库时会请求一次性的 workspace **信任（trust）授权**；授权之前不会执行
仓库内的钩子，需要手动跑上面的命令。

## 目录与模块

| 路径 | 职责 |
| --- | --- |
| `src/main.rs` | 装配、日志、启动序列、价格方案定时同步、优雅退出、`--healthcheck` |
| `src/config.rs` | 环境变量（`ZB_` 前缀）→ 配置；凭据支持 `*_FILE` |
| `src/routes.rs` | HTTP 路由、Bearer 中间件、调用方/网关身份透传、错误映射 |
| `src/upstream.rs` | 出站请求：Web 页面、OpenAPI 转发、移动端转发、转发层 TTL 缓存 |
| `src/session.rs` | Web 会话：账号密码登录、Cookie 复用、失效自动重登 |
| `src/schemes.rs` | 价格方案：详情页解析、镜像落盘与同步、按客户+商品+单位取价 |
| `src/contracts.rs` | 合同明细自定义字段（业务类型 4102）：经老版「合同修改」页写入，用独立 `ZB_SAVE_USER` 会话 |
| `src/crypto.rs` | 登录表单编码（base64 + 换位 + 盐）与 `ord` 掩码 |
| `src/cache.rs` | 极简 TTL 缓存（无 LRU，超容量清最旧） |
| `src/error.rs` | `ApiError` → `{"ok":false,"error":{...}}` 统一信封 |
| `docs/` | `API.md` 对外契约、`ARCHITECTURE.md` 模块与数据流、`REVERSE-ENGINEERING.md` 逆向结论、`OPERATIONS.md` 部署运维 |
| `deploy/` | `docker-compose.yml` 单机部署示例 |
| `.github/workflows/` | `ci.yml`（fmt/clippy/test；仅 `v*` 标签构建镜像）、`cleanup.yml`（手动清理镜像） |
| `scripts/` | `worktree-setup.sh`，由 `orca.yaml` 调用 |

## 常用命令（与 CI 一致）

CI 的 check job（`.github/workflows/ci.yml`）跑下面三条；`--locked` 保证不悄悄改 `Cargo.lock`：

```bash
cargo fmt --check
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
```

本地运行（需要能访问智邦实例的地址与账号）：

```bash
cp .env.example .env && $EDITOR .env     # 至少填 ZB_BASE_URL、ZB_WEB_USER、ZB_WEB_PASSWORD
set -a && . ./.env && set +a
cargo run
curl -s localhost:8099/healthz | jq
```

构建与部署：

```bash
cargo build --release                    # 产物 target/release/zhibang-bridge
docker compose -f deploy/docker-compose.yml up -d   # 镜像 ghcr.io/woveln/zhibang-bridge:latest
```

配置全部来自 `ZB_*` 环境变量（默认只监听 `127.0.0.1:8099`，状态目录 `./var`）。`.env`、`var/`
和镜像文件不入库。发版由维护者在 `main` 上打 `v*` 标签触发，标签必须等于 `Cargo.toml` 的
`version`，否则 CI 失败——**不要**自行改版本号或发版，除非任务明确要求。

## 工作流约定

- **分支从 `main` 起**，一个任务一个 worktree/分支/PR。命名用 `feat/<简短主题>`、
  `fix/<简短主题>`、`chore/<简短主题>`、`docs/<简短主题>`。
- **提交信息沿用仓库现有风格**：`feat:`、`fix:`、`chore:`、`chore(release):`、`docs(ops):`、
  `ci:` 等前缀 + 中文摘要（可带括号 scope），例如 `fix(ci): 关闭 provenance/sbom attestation`。
- 改动**必须带测试**；解析、金额、会话、编码一类的纯逻辑要有单测，页面解析用合成页面固件，
  不要把生产页面（含客户名、价格）贴进仓库。网络逻辑不写集成测试，用 `/v1/raw` + 真机冒烟，
  冒烟结论写进提交说明/PR。
- **PR 描述写清三件事**：根因、改法、验证命令与输出结论。不要写不存在的 `Closes #...`。
- **不要直接改 `main`、不要自行合并 PR、不要改版本号/发版流程**，除非任务明确要求；合并留给
  维护者/协调者。
- **只改本仓库**。`erp-sales-ordering`（销售开单）是另一个仓库，网关侧问题不越界改它，只保证
  对外契约稳定；新接口或字段变更必须同步更新 [docs/API.md](docs/API.md)。

## 关键约定

1. **错误必须显式**：解析失败返回 `upstream_error`，不要猜默认值、不要用空数组冒充成功。
2. **金额不用浮点**：内部用整数（分或万分之一元），对外字符串原样透传并额外给 `price_e4`。
3. **凭据永不落盘、永不进日志**：只从环境变量或 `*_FILE` 读，日志里的账号必须打码。
4. **写操作不自动重试**：智邦写接口没有幂等键，只对读请求和 token 失效重试一次。
5. **解析按列名，不按下标**：自定义字段会增删，`headers[].dbname` 才是稳定标识。
6. **新接口三件套**：实现 + 单测（含“结构变化必须报错”）+ 文档（API 与逆向文档两处）。
7. **不新增依赖**，除非确有必要并在 PR 里写清理由。
8. **逆向只读**：不在生产实例做写入式验证；用专用账号；先确认响应形态，避免触发登录失败锁定。
   新发现的页面结构/参数**当天**写进 `docs/REVERSE-ENGINEERING.md`。

## 文档索引

- [README.md](README.md)：能力概览、接口一览、快速开始；
- [docs/API.md](docs/API.md)：对外契约，改接口必须同步；
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)：模块、数据流、失败语义、如何新增逆向接口；
- [docs/REVERSE-ENGINEERING.md](docs/REVERSE-ENGINEERING.md)：登录协议、方案页结构、字段映射、升级回归清单；
- [docs/OPERATIONS.md](docs/OPERATIONS.md)：构建安装、Docker、配置、日志、排障、安全。
