# syntax=docker/dockerfile:1.7

# 构建阶段：musl 目标 → 全静态二进制，运行阶段才可能用 scratch。
FROM rust:1.99-bookworm AS builder

RUN apt-get update \
 && apt-get install -y --no-install-recommends musl-tools build-essential pkg-config \
 && rm -rf /var/lib/apt/lists/* \
 && rustup target add x86_64-unknown-linux-musl

WORKDIR /build

# 先只拷依赖清单，用空 main 预热依赖编译；依赖不变时这层命中缓存。
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src \
 && echo 'fn main() {}' > src/main.rs \
 && cargo build --release --locked --target x86_64-unknown-linux-musl \
 && rm -rf src \
       target/x86_64-unknown-linux-musl/release/zhibang-bridge \
       target/x86_64-unknown-linux-musl/release/deps/zhibang_bridge-*

COPY src ./src
# 构建上下文里的 mtime 可能早于预热层，显式刷新，避免 cargo 误判"没变化"。
RUN find src -exec touch {} + \
 && cargo build --release --locked --target x86_64-unknown-linux-musl \
 && strip target/x86_64-unknown-linux-musl/release/zhibang-bridge \
 && mkdir -p /empty-state

# 运行阶段：scratch。镜像里只有一个静态二进制 + 一个空的状态目录，
# 没有 shell、没有包管理器、没有 libc。
FROM scratch

COPY --from=builder --chown=10001:10001 \
     /build/target/x86_64-unknown-linux-musl/release/zhibang-bridge /usr/local/bin/zhibang-bridge
# 预建可写目录（uid 10001），卷挂上来时权限不会挡住镜像落盘
COPY --from=builder --chown=10001:10001 /empty-state/ /var/lib/zhibang-bridge/

ENV ZB_BIND=0.0.0.0:8099 \
    ZB_STATE_DIR=/var/lib/zhibang-bridge \
    ZB_LOG_FORMAT=text \
    RUST_LOG=info,zhibang_bridge=debug

USER 10001:10001
WORKDIR /var/lib/zhibang-bridge
EXPOSE 8099

# scratch 里没有 shell/curl，探活由二进制自带的 --healthcheck 子命令完成（见 src/main.rs）
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/zhibang-bridge", "--healthcheck"]

ENTRYPOINT ["/usr/local/bin/zhibang-bridge"]
