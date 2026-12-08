#!/usr/bin/env bash
# Orca worktree 初始化脚本：由仓库根的 orca.yaml 调用。
#
#   bash scripts/worktree-setup.sh                # setup：每次新建 worktree 后跑
#   bash scripts/worktree-setup.sh --initialize   # initialize：每台机器首次准备仓库时跑
#
# 只做本地工具链检查与依赖预取，不访问智邦、不跑 docker、不部署。
# 默认不构建：每个 worktree 的 target/ 约 800M，而冷构建只要十几秒。
# 需要预热时设 BUILD=1（或加 --build）。幂等，重复执行安全。

set -uo pipefail

ROOT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)" || {
  echo "[worktree-setup] 错误: 无法定位仓库根目录" >&2
  exit 1
}
cd "$ROOT_DIR" || {
  echo "[worktree-setup] 错误: 无法进入仓库根目录 $ROOT_DIR" >&2
  exit 1
}

info() { printf '[worktree-setup] %s\n' "$*"; }
warn() { printf '[worktree-setup] 警告: %s\n' "$*" >&2; }
error() { printf '[worktree-setup] 错误: %s\n' "$*" >&2; }

usage() {
  cat <<'EOF'
用法: bash scripts/worktree-setup.sh [--initialize] [--build]

  (无参数)       检查工具链、cargo fetch --locked；默认不构建（不产生 target/）
  --build        额外执行 cargo build --all-targets（也可用 BUILD=1 环境变量）
  --initialize   一次性准备 rustfmt / clippy 组件
  -h, --help     显示本帮助
EOF
}

MODE="setup"
DO_BUILD="${BUILD:-0}"
while [ $# -gt 0 ]; do
  case "$1" in
    --initialize) MODE="initialize" ;;
    --build) DO_BUILD=1 ;;
    -h|--help) usage; exit 0 ;;
    *) error "未知参数: $1"; usage >&2; exit 2 ;;
  esac
  shift
done

check_required_tool() {
  local tool="$1"
  if ! command -v "$tool" >/dev/null 2>&1; then
    error "找不到 $tool。请先安装 Rust 工具链（https://rustup.rs），再重跑本脚本。"
    exit 1
  fi
}

print_tool_versions() {
  check_required_tool cargo
  check_required_tool rustc
  info "cargo   $(cargo --version)"
  info "rustc   $(rustc --version)"
}

check_optional_components() {
  if command -v rustup >/dev/null 2>&1; then
    info "rustup  $(rustup --version 2>&1 | head -n 1)"
  else
    warn "未找到 rustup；如果 cargo fmt / cargo clippy 不可用，请手动安装对应组件。"
  fi

  if ! cargo fmt --version >/dev/null 2>&1; then
    warn "rustfmt 不可用，cargo fmt --check 会失败。可执行：rustup component add rustfmt"
  fi
  if ! cargo clippy --version >/dev/null 2>&1; then
    warn "clippy 不可用，cargo clippy 会失败。可执行：rustup component add clippy"
  fi
}

initialize() {
  info "一次性工具链准备（rustfmt / clippy）"
  check_required_tool cargo
  check_required_tool rustc

  if command -v rustup >/dev/null 2>&1; then
    info "rustup  $(rustup --version 2>&1 | head -n 1)"
    local component
    for component in rustfmt clippy; do
      if rustup component add "$component"; then
        info "$component 组件就绪"
      else
        # 离线或镜像源不可用时不应阻塞 worktree 创建，交给 setup 再检查。
        warn "rustup component add $component 失败；可稍后手动执行，或检查镜像源/网络。"
      fi
    done
  else
    warn "未找到 rustup，跳过组件安装；依赖系统包管理器提供 cargo/rustfmt/clippy。"
  fi

  check_optional_components
  info "工具链准备完成。"
}

setup() {
  info "仓库: $ROOT_DIR"
  print_tool_versions
  check_optional_components

  info "预取依赖（cargo fetch --locked）..."
  if ! cargo fetch --locked; then
    error "cargo fetch --locked 失败：依赖没有按 Cargo.lock 预取成功。"
    error "请检查网络、代理或 CARGO_HOME 后重跑：bash scripts/worktree-setup.sh"
    exit 1
  fi
  info "依赖已按 Cargo.lock 预取。"

  if [ "${DO_BUILD:-0}" = "1" ]; then
    info "BUILD=1/--build，执行 cargo build --all-targets..."
    if cargo build --all-targets; then
      info "cargo build --all-targets 通过。"
    else
      # 构建不是硬性门槛：记录警告但不让 worktree 初始化整体失败。
      warn "cargo build --all-targets 失败（不阻塞 worktree 初始化）。修复后重跑：bash scripts/worktree-setup.sh --build"
    fi
  else
    info "已跳过预构建（每个 worktree 的 target/ 约 800M，冷构建约十几秒）；需要时用 BUILD=1 bash scripts/worktree-setup.sh"
  fi

  info "完成。提交前验证：cargo fmt --check && cargo test --locked && cargo clippy --all-targets --locked -- -D warnings"
}

case "$MODE" in
  initialize) initialize ;;
  setup) setup ;;
esac
