# syntax=docker/dockerfile:1.7

# 构建阶段：先按依赖清单预热，改业务代码不会重编依赖树。
FROM rust:1.99-bookworm AS builder
WORKDIR /build

COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src \
 && echo 'fn main() {}' > src/main.rs \
 && cargo build --release --locked \
 && rm -rf src target/release/zhibang-bridge target/release/deps/zhibang_bridge-*

COPY src ./src
# 构建上下文里的 mtime 可能早于上面的预热层，显式刷新，避免 cargo 误判"没变化"。
RUN find src -exec touch {} + \
 && cargo build --release --locked

# 运行阶段：单二进制 + 时区/证书数据，非 root 运行。
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*

RUN groupadd --system --gid 10001 zhibang \
 && useradd --system --uid 10001 --gid zhibang --home-dir /var/lib/zhibang-bridge --no-create-home zhibang \
 && mkdir -p /var/lib/zhibang-bridge \
 && chown zhibang:zhibang /var/lib/zhibang-bridge

COPY --from=builder /build/target/release/zhibang-bridge /usr/local/bin/zhibang-bridge

# 容器内必须监听 0.0.0.0，否则 docker 端口映射打不进来；只回环的安全边界交给 compose 的 ports 绑定。
ENV ZB_BIND=0.0.0.0:8099 \
    ZB_STATE_DIR=/var/lib/zhibang-bridge \
    ZB_LOG_FORMAT=text \
    RUST_LOG=info,zhibang_bridge=debug

USER 10001:10001
WORKDIR /var/lib/zhibang-bridge
VOLUME ["/var/lib/zhibang-bridge"]
EXPOSE 8099

# 改过 ZB_BIND 端口时要同步改这里（镜像内默认 8099）。
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD curl -fsS "http://127.0.0.1:8099/healthz" > /dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/zhibang-bridge"]
