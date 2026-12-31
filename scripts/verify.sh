#!/usr/bin/env bash
# 一条命令跑完全部验证：本机测试 + 三平台交叉检查 + 真机自检。
#
# 用法：scripts/verify.sh [真机烟测]
#   不带参数    只跑测试与交叉检查（不影响系统音量、不出声音）
#   带任何参数  额外跑真机烟测（会短暂播放一段 1kHz 测试音来验证采集链路）
set -uo pipefail
cd "$(dirname "$0")/.."
fails=0
step() { printf '\n\033[1m== %s ==\033[0m\n' "$1"; }
check() { if [ "$1" -ne 0 ]; then printf '\033[31m✗ %s\033[0m\n' "$2"; fails=$((fails+1)); else printf '\033[32m✓ %s\033[0m\n' "$2"; fi; }

# 跑测试并汇总所有 test binary 的结果（只 tail 会漏掉别的 target）
run_tests() {
  local out rc
  out=$(cargo test --locked "$@" 2>&1)
  rc=$?
  # Cargo 在文件名冲突时仍可能返回 0，必须在汇总前检查原始输出。
  if grep -Fq 'output filename collision' <<< "$out"; then
    printf '%s\n' "$out" >&2
    return 1
  fi
  if [ "$rc" -ne 0 ]; then
    printf '%s\n' "$out" >&2
    return "$rc"
  fi
  printf '%s\n' "$out" | awk '/^test result/ {print "  " $0; n++; p+=$4; f+=$6}
    END {printf "  合计：passed=%d failed=%d\n", p, f; exit (!n || f>0)}'
}

step "本机单元 + 集成测试（默认 feature）"
run_tests; check "$?" "cargo test"
step "无默认 feature 测试"
run_tests --no-default-features; check "$?" "cargo test --no-default-features"
step "全部 feature 测试"
run_tests --workspace --all-features; check "$?" "cargo test --workspace --all-features"

# 注意：这里**不能**用 --all-features 交叉检查 —— `online` 依赖的 ureq 会拉进 ring，
# 而 ring 的构建脚本需要目标平台的 C 工具链（在 macOS 上交叉编译 ring 到 Windows/Linux 会失败）。
# 这是构建工具链的限制，不是代码问题：在目标平台上原生构建 --all-features 是正常的。
for target in x86_64-pc-windows-msvc x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
  step "交叉检查 $target（默认 feature + embedded）"
  if ! rustup target list --installed | grep -q "^$target$"; then
    echo "（未安装该 target，跳过：rustup target add $target）"
    continue
  fi
  cargo check --locked --target "$target" --all-targets
  check "$?" "cargo check --target $target"
  cargo check --locked --target "$target" --all-targets --features embedded
  check "$?" "cargo check --target $target --features embedded"
done

if [ "$#" -gt 0 ]; then
  step "真机自检"
  cargo build --locked --release >/dev/null 2>&1 || { check 1 "release 构建"; exit $fails; }
  BIN=./target/release/media-bridge
  $BIN diagnose
  check "$?" "diagnose"
  if [ "$(uname)" = "Darwin" ]; then
    step "采集链路（放 1kHz 测试音 6 秒，然后核对频谱段）"
    verify_tone() (
      work=$(mktemp -d) || exit 1
      player=""
      cleanup() {
        if [ -n "$player" ]; then
          kill "$player" 2>/dev/null || true
          wait "$player" 2>/dev/null || true
        fi
        rm -rf "$work"
      }
      trap cleanup EXIT
      ffmpeg -y -v error -f lavfi -i "sine=frequency=1000:duration=6" -ar 48000 -ac 2 "$work/tone.wav" || exit 1
      afplay -v 0.3 "$work/tone.wav" &
      player=$!
      sleep 1
      kill -0 "$player" || exit 1
      "$BIN" capture 2 --pcm --out "$work/output.wav" || exit 1
      "$BIN" spectrum --wav "$work/output.wav" --json | tail -1 | grep -E '"peakBand":26[,}]'
    )
    verify_tone
    check "$?" "采集 1kHz 峰值段 26"
  fi
fi

printf '\n'
if [ "$fails" -eq 0 ]; then printf '\033[32m全部通过\033[0m\n'; else printf '\033[31m%d 项失败\033[0m\n' "$fails"; fi
exit "$fails"
