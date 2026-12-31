#!/usr/bin/env bash
# 隔离 Cargo 和目标列表，验证之前成功的摘要或后一次检查不能掩盖失败。
set -eu
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cat > "$tmp/rustup" <<'STUB'
#!/usr/bin/env bash
echo x86_64-unknown-linux-gnu
STUB
cat > "$tmp/cargo" <<'STUB'
#!/usr/bin/env bash
if [[ $1 == test ]]; then
  echo 'test result: ok. 3 passed; 0 failed;'
  if [[ $CASE == collision && "$*" == *--workspace* ]]; then
    echo 'warning: output filename collision at target/debug/deps/libmedia_bridge_mac_helper.dylib' >&2
  fi
  if [[ $CASE == test && $# == 2 ]]; then exit 101; fi
elif [[ $CASE == check && "$*" != *embedded* ]]; then
  exit 101
fi
exit 0
STUB
chmod +x "$tmp/cargo" "$tmp/rustup"
export PATH="$tmp:$PATH"
CASE=ok bash scripts/verify.sh > "$tmp/log"
for kind in test check collision; do
  if CASE=$kind bash scripts/verify.sh > "$tmp/log" 2>&1; then
    echo "未捕获 $kind 失败" >&2
    exit 1
  fi
  grep -q '1 项失败' "$tmp/log"
done
