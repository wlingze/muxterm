#!/usr/bin/env bash
# 编译 Windows 安装包（Inno Setup）→ ./build/windows/muxterm-windows-x86_64-setup*.exe
#
# 依赖：
#   - 已构建的 ./build/windows/muxterm.exe（先跑 scripts/build-gpui-windows.sh --release）
#   - Inno Setup 6.5+（GitHub windows-latest 自带；本地可用 winget install JRSoftware.InnoSetup）
#
# 用法（Git Bash）:
#   ./scripts/build-installer-windows.sh
#   MUXTERM_BUILD_VERSION=v2.0.0 ./scripts/build-installer-windows.sh
#   ISCC="/c/Program Files (x86)/Inno Setup 6/ISCC.exe" ./scripts/build-installer-windows.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
source "$ROOT/scripts/build-common.sh"

OS_NAME="$(detect_os)"
if [[ "$OS_NAME" != "windows" ]]; then
  echo "ERROR: Windows 安装包只能在 Windows 上编译（当前: $OS_NAME）" >&2
  echo "       Linux/macOS 上可以检查脚本语法: bash -n scripts/build-installer-windows.sh" >&2
  exit 1
fi

OUT_DIR="${MUXTERM_INSTALLER_OUTPUT:-$ROOT/build/windows}"
INPUT_DIR="${MUXTERM_INSTALLER_INPUT:-$OUT_DIR}"
if [[ ! -f "$INPUT_DIR/muxterm.exe" ]]; then
  echo "ERROR: 缺少 $INPUT_DIR/muxterm.exe" >&2
  echo "       先运行 ./scripts/build-gpui-windows.sh --release" >&2
  exit 1
fi

# 版本来源：CI 用 FS_VERSION（带 v）保证文件名与发布产物一致；
# 本地回退到 MUXTERM_BUILD_VERSION（build.rs 注入）或 Cargo.toml。
VERSION_RAW="${FS_VERSION:-${MUXTERM_BUILD_VERSION:-}}"
if [[ -z "$VERSION_RAW" ]]; then
  VERSION_RAW="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
fi
VERSION_RAW="${VERSION_RAW:-0.0.0}"
# 文件名保留 CI 的 FS_VERSION（可能带 v）；Inno 的 AppVersion 去掉 v 前缀。
PACKAGE_VERSION="$VERSION_RAW"
APP_VERSION="${VERSION_RAW#v}"

# Inno 的 VersionInfoVersion 只接受数字段；v1.2.3-beta.1 → 1.2.3.0。
NUMERIC_VERSION="$(printf '%s' "${APP_VERSION#v}" | grep -oE '^[0-9]+(\.[0-9]+){0,3}' || true)"
NUMERIC_VERSION="${NUMERIC_VERSION:-0.0.0}"
IFS='.' read -r -a NUMERIC_PARTS <<< "$NUMERIC_VERSION"
while (( ${#NUMERIC_PARTS[@]} < 4 )); do
  NUMERIC_PARTS+=(0)
done
NUMERIC_VERSION="${NUMERIC_PARTS[0]}.${NUMERIC_PARTS[1]}.${NUMERIC_PARTS[2]}.${NUMERIC_PARTS[3]}"

find_iscc() {
  if [[ -n "${ISCC:-}" ]]; then
    printf '%s' "$ISCC"
    return 0
  fi
  local name
  for name in iscc ISCC; do
    if command -v "$name" >/dev/null 2>&1; then
      command -v "$name"
      return 0
    fi
  done
  local candidate
  local candidates=(
    "/c/Program Files (x86)/Inno Setup 6/ISCC.exe"
    "/c/Program Files/Inno Setup 6/ISCC.exe"
    "/c/Program Files (x86)/Inno Setup 7/ISCC.exe"
    "/c/Program Files/Inno Setup 7/ISCC.exe"
  )
  if [[ -n "${LOCALAPPDATA:-}" ]]; then
    candidates+=("$(cygpath -u "$LOCALAPPDATA")/Programs/Inno Setup 6/ISCC.exe")
    candidates+=("$(cygpath -u "$LOCALAPPDATA")/Programs/Inno Setup 7/ISCC.exe")
  fi
  for candidate in "${candidates[@]}"; do
    if [[ -x "$candidate" ]]; then
      printf '%s' "$candidate"
      return 0
    fi
  done
  return 1
}

if ! ISCC_BIN="$(find_iscc)"; then
  echo "ERROR: 找不到 ISCC.exe（Inno Setup 6.5+）" >&2
  echo "       安装: winget install JRSoftware.InnoSetup" >&2
  echo "       或设置 ISCC=/path/to/ISCC.exe" >&2
  exit 1
fi

mkdir -p "$OUT_DIR"
echo "==> ISCC: $ISCC_BIN"
echo "==> app version: $APP_VERSION (package $PACKAGE_VERSION, numeric $NUMERIC_VERSION)"
echo "==> input: $INPUT_DIR"

# Git Bash/MSYS2 auto-converts arguments that look like POSIX paths, which
# rewrites /D... and /O... into drive paths so ISCC sees multiple script
# filenames. Convert every path explicitly and disable MSYS argument conversion.
ISCC_SCRIPT="$(cygpath -w "$ROOT/installer/windows/muxterm.iss")"
ISCC_INPUT_DIR="$(cygpath -w "$INPUT_DIR")"
ISCC_OUT_DIR="$(cygpath -w "$OUT_DIR")"
MSYS2_ARG_CONV_EXCL='*' MSYS_NO_PATHCONV=1 \
"$ISCC_BIN" \
  "/DAppVersion=$APP_VERSION" \
  "/DPackageVersion=$PACKAGE_VERSION" \
  "/DAppVersionNumeric=$NUMERIC_VERSION" \
  "/DInputDir=$ISCC_INPUT_DIR" \
  "/O$ISCC_OUT_DIR" \
  "$ISCC_SCRIPT"

VERSIONED="$OUT_DIR/muxterm-windows-x86_64-setup-$PACKAGE_VERSION.exe"
STABLE="$OUT_DIR/muxterm-windows-x86_64-setup.exe"
if [[ ! -f "$VERSIONED" ]]; then
  echo "ERROR: 编译结束但找不到 $VERSIONED" >&2
  ls -la "$OUT_DIR" >&2
  exit 1
fi

(
  cd "$OUT_DIR"
  sha256sum "$(basename "$VERSIONED")" > "$(basename "$VERSIONED").sha256"
)
cp -f "$VERSIONED" "$STABLE"
(
  cd "$OUT_DIR"
  sha256sum "$(basename "$STABLE")" > "$(basename "$STABLE").sha256"
)

echo "==> done: $VERSIONED"
echo "==> stable copy: $STABLE"
ls -l "$VERSIONED" "$STABLE"
