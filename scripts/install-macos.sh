#!/usr/bin/env bash
set -euo pipefail

DEFAULT_REPO="${AGENTCREW_REPO:-Ning9527fff/AgentCrew}"
DEFAULT_VERSION="${AGENTCREW_VERSION:-latest}"
DEFAULT_INSTALL_DIR="${AGENTCREW_INSTALL_DIR:-/Applications}"

REPO="${DEFAULT_REPO}"
REQUESTED_VERSION="${DEFAULT_VERSION}"
INSTALL_DIR="${DEFAULT_INSTALL_DIR}"
FROM_ZIP=""
EXPECTED_SHA256=""
NO_OPEN=0
TMP_DIR=""

print_usage() {
  cat <<'EOF'
AgentCrew macOS 一键安装脚本

用法:
  install-macos.sh [选项]
  curl -fsSL https://raw.githubusercontent.com/Ning9527fff/AgentCrew/main/scripts/install-macos.sh | bash
  curl -fsSL https://raw.githubusercontent.com/Ning9527fff/AgentCrew/main/scripts/install-macos.sh | bash -s -- [选项]

选项:
  --repo <owner/repo>     指定 GitHub 仓库（默认: AGENTCREW_REPO 或 Ning9527fff/AgentCrew）
  --version <ver|latest>  指定安装版本，如 0.1.54、v0.1.54 或 latest（默认: AGENTCREW_VERSION 或 latest）
  --install-dir <dir>     指定安装目标目录（默认: AGENTCREW_INSTALL_DIR 或 /Applications）
  --user                  安装至当前用户目录（等价于 --install-dir "$HOME/Applications"）
  --from-zip <path>       使用本地已下载的 .app.zip 安装（跳过网络下载）
  --sha256 <hex>          显式指定期望的 64 位十六进制 SHA-256 摘要进行强制比对
  --no-open               安装完成后不自动启动 AgentCrew
  -h, --help              显示本帮助说明并退出
EOF
}

fail() {
  printf '错误：%s\n' "$1" >&2
  exit 1
}

info() {
  printf '==> %s\n' "$1"
}

cleanup() {
  if [ -n "${TMP_DIR}" ] && [ -d "${TMP_DIR}" ]; then
    rm -rf "${TMP_DIR}"
  fi
}

validate_no_newline() {
  local label="$1"
  local value="$2"
  case "${value}" in
    *$'\n'*|*$'\r'*)
      fail "${label}不能包含换行符。"
      ;;
  esac
}

validate_repo() {
  local repo="$1"
  validate_no_newline "仓库参数 --repo " "${repo}"

  if ! printf '%s\n' "${repo}" | LC_ALL=C grep -Eq '^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$'; then
    fail "无效的 --repo 格式 \"${repo}\"，期望格式为 <owner>/<repo>（仅允许字母、数字、点、下划线与连字符）。"
  fi

  local owner="${repo%%/*}"
  local name="${repo#*/}"
  if [ "${owner}" = "." ] || [ "${owner}" = ".." ] || [ "${name}" = "." ] || [ "${name}" = ".." ]; then
    fail "无效的 --repo 格式 \"${repo}\"，不允许使用相对路径段。"
  fi
  case "${repo}" in
    ../*|*/..|*/../*|*..*|.*/*|-*/*)
      fail "无效的 --repo 格式 \"${repo}\"，仓库所有者或名称不合法。"
      ;;
  esac
}

validate_version_token() {
  local raw="$1"
  validate_no_newline "版本参数 --version " "${raw}"

  if [ "${raw}" = "latest" ]; then
    return 0
  fi

  if ! printf '%s\n' "${raw}" | LC_ALL=C grep -Eq '^[0-9A-Za-z._+-]+$'; then
    fail "无效的版本号 \"${raw}\"，仅允许字母、数字及 ._+- 字符。"
  fi

  case "${raw}" in
    .|..|*..*|.*|-*|+*)
      fail "无效的版本号 \"${raw}\"。"
      ;;
  esac

  local stripped="${raw#v}"
  if [ -z "${stripped}" ]; then
    fail "无效的版本号 \"${raw}\"，缺少具体版本数字。"
  fi
}

validate_sha256() {
  local digest="$1"
  validate_no_newline "摘要参数 --sha256 " "${digest}"

  if ! printf '%s\n' "${digest}" | LC_ALL=C grep -Eq '^[0-9A-Fa-f]{64}$'; then
    fail "无效的 --sha256 值 \"${digest}\"，必须为 64 位十六进制字符串。"
  fi
}

extract_sha256_from_sums() {
  local sums_file="$1"
  local target_name="$2"
  awk -v target="${target_name}" '
    NF >= 2 {
      file = $2
      sub(/^\*/, "", file)
      if (file == target) {
        print tolower($1)
        exit
      }
    }
  ' "${sums_file}"
}

resolve_latest_tag() {
  local repo="$1"
  local effective_url=""
  local resolved_tag=""

  effective_url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/${repo}/releases/latest" 2>/dev/null || true)"
  case "${effective_url}" in
    */releases/tag/v*)
      resolved_tag="v${effective_url##*/releases/tag/v}"
      resolved_tag="${resolved_tag%%\?*}"
      resolved_tag="${resolved_tag%%#*}"
      resolved_tag="${resolved_tag%/}"
      ;;
    */releases/tag/*)
      resolved_tag="${effective_url##*/releases/tag/}"
      resolved_tag="${resolved_tag%%\?*}"
      resolved_tag="${resolved_tag%%#*}"
      resolved_tag="${resolved_tag%/}"
      ;;
  esac

  if [ -z "${resolved_tag}" ]; then
    local api_json=""
    api_json="$(curl -fsSL "https://api.github.com/repos/${repo}/releases/latest" 2>/dev/null || true)"
    if [ -n "${api_json}" ]; then
      resolved_tag="$(printf '%s\n' "${api_json}" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
    fi
  fi

  if [ -z "${resolved_tag}" ]; then
    fail "无法解析仓库 ${repo} 的最新 Release 版本。请检查网络连接、确认仓库存在公开 Release，或通过 --version <版本号> 指定版本。"
  fi

  validate_version_token "${resolved_tag}"
  printf '%s\n' "${resolved_tag}"
}

while [ $# -gt 0 ]; do
  case "$1" in
    --repo)
      [ $# -ge 2 ] || fail "参数 --repo 需要提供 <owner/repo>。"
      REPO="$2"
      shift 2
      ;;
    --repo=*)
      REPO="${1#*=}"
      shift
      ;;
    --version)
      [ $# -ge 2 ] || fail "参数 --version 需要提供版本号或 latest。"
      REQUESTED_VERSION="$2"
      shift 2
      ;;
    --version=*)
      REQUESTED_VERSION="${1#*=}"
      shift
      ;;
    --install-dir)
      [ $# -ge 2 ] || fail "参数 --install-dir 需要提供目标目录路径。"
      INSTALL_DIR="$2"
      shift 2
      ;;
    --install-dir=*)
      INSTALL_DIR="${1#*=}"
      shift
      ;;
    --user)
      [ -n "${HOME:-}" ] || fail "未检测到 HOME 环境变量，无法使用 --user，请改用 --install-dir 指定目录。"
      INSTALL_DIR="${HOME}/Applications"
      shift
      ;;
    --from-zip)
      [ $# -ge 2 ] || fail "参数 --from-zip 需要提供本地 .app.zip 文件路径。"
      FROM_ZIP="$2"
      shift 2
      ;;
    --from-zip=*)
      FROM_ZIP="${1#*=}"
      shift
      ;;
    --sha256)
      [ $# -ge 2 ] || fail "参数 --sha256 需要提供 64 位十六进制 SHA-256 摘要。"
      EXPECTED_SHA256="$2"
      shift 2
      ;;
    --sha256=*)
      EXPECTED_SHA256="${1#*=}"
      shift
      ;;
    --no-open)
      NO_OPEN=1
      shift
      ;;
    -h|--help)
      print_usage
      exit 0
      ;;
    *)
      fail "未知参数 \"$1\"。请运行 --help 查看支持的选项。"
      ;;
  esac
done

validate_repo "${REPO}"
validate_version_token "${REQUESTED_VERSION}"

if [ -n "${EXPECTED_SHA256}" ]; then
  validate_sha256 "${EXPECTED_SHA256}"
  EXPECTED_SHA256="$(printf '%s' "${EXPECTED_SHA256}" | tr 'A-F' 'a-f')"
fi

validate_no_newline "安装目录 --install-dir " "${INSTALL_DIR}"
while [ "${INSTALL_DIR}" != "/" ] && [ "${INSTALL_DIR%/}" != "${INSTALL_DIR}" ]; do
  INSTALL_DIR="${INSTALL_DIR%/}"
done
if [ -z "${INSTALL_DIR}" ] || [ "${INSTALL_DIR}" = "/" ]; then
  fail "安装目录 --install-dir 不能为空且不能为根目录 /。"
fi

OS_NAME="$(uname -s)"
if [ "${OS_NAME}" != "Darwin" ]; then
  fail "此安装脚本仅支持 macOS（Darwin），当前系统为 ${OS_NAME}。"
fi

MACHINE_ARCH="$(uname -m)"
case "${MACHINE_ARCH}" in
  arm64|aarch64)
    ASSET_ARCH="aarch64"
    ;;
  x86_64)
    ASSET_ARCH="x64"
    ;;
  *)
    fail "不支持的 macOS CPU 架构 \"${MACHINE_ARCH}\"（仅支持 arm64/aarch64 与 x86_64）。"
    ;;
esac

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/agentcrew-install.XXXXXX")"
trap cleanup EXIT

VERSION=""
TAG=""
ZIP_PATH=""
ZIP_BASENAME=""

if [ -n "${FROM_ZIP}" ]; then
  validate_no_newline "本地压缩包路径 --from-zip " "${FROM_ZIP}"
  if [ ! -f "${FROM_ZIP}" ]; then
    fail "未找到指定的本地压缩包：${FROM_ZIP}"
  fi

  ZIP_PATH="${FROM_ZIP}"
  ZIP_BASENAME="$(basename "${ZIP_PATH}")"
  info "使用本地安装包: ${ZIP_PATH}"

  ACTUAL_SHA256="$(shasum -a 256 "${ZIP_PATH}" | awk '{print tolower($1)}')"
  if [ -n "${EXPECTED_SHA256}" ]; then
    if [ "${ACTUAL_SHA256}" != "${EXPECTED_SHA256}" ]; then
      fail "SHA-256 校验失败（与 --sha256 指定摘要不匹配，期望 ${EXPECTED_SHA256}，实际 ${ACTUAL_SHA256}），已中止安装。"
    fi
    info "SHA-256 校验通过 (${ACTUAL_SHA256})"
  else
    LOCAL_SUMS_FILE="$(dirname "${ZIP_PATH}")/SHA256SUMS.txt"
    if [ -f "${LOCAL_SUMS_FILE}" ]; then
      SUMS_SHA256="$(extract_sha256_from_sums "${LOCAL_SUMS_FILE}" "${ZIP_BASENAME}")"
      if [ -n "${SUMS_SHA256}" ]; then
        validate_sha256 "${SUMS_SHA256}"
        if [ "${ACTUAL_SHA256}" != "${SUMS_SHA256}" ]; then
          fail "SHA-256 校验失败（与同目录 SHA256SUMS.txt 不匹配，期望 ${SUMS_SHA256}，实际 ${ACTUAL_SHA256}），已中止安装。"
        fi
        info "已通过同目录 SHA256SUMS.txt 完成 SHA-256 校验 (${ACTUAL_SHA256})"
      fi
    fi
  fi
else
  if [ "${REQUESTED_VERSION}" = "latest" ]; then
    info "正在解析 ${REPO} 最新发行版本..."
    RESOLVED_TAG="$(resolve_latest_tag "${REPO}")"
    VERSION="${RESOLVED_TAG#v}"
    TAG="v${VERSION}"
  else
    VERSION="${REQUESTED_VERSION#v}"
    TAG="v${VERSION}"
  fi

  ZIP_BASENAME="AgentCrew_${VERSION}_${ASSET_ARCH}.app.zip"
  ZIP_URL="https://github.com/${REPO}/releases/download/${TAG}/${ZIP_BASENAME}"
  SUMS_URL="https://github.com/${REPO}/releases/download/${TAG}/SHA256SUMS.txt"
  ZIP_PATH="${TMP_DIR}/${ZIP_BASENAME}"

  info "检测到系统架构 ${MACHINE_ARCH} -> 下载 ${TAG}/${ZIP_BASENAME} ..."
  if ! curl -fL --retry 2 --connect-timeout 15 -o "${ZIP_PATH}" "${ZIP_URL}"; then
    fail "下载安装包失败：${ZIP_URL}（请确认版本 ${TAG} 已发布对应架构资产）。"
  fi

  ACTUAL_SHA256="$(shasum -a 256 "${ZIP_PATH}" | awk '{print tolower($1)}')"
  if [ -n "${EXPECTED_SHA256}" ]; then
    if [ "${ACTUAL_SHA256}" != "${EXPECTED_SHA256}" ]; then
      fail "SHA-256 校验失败（与 --sha256 指定摘要不匹配，期望 ${EXPECTED_SHA256}，实际 ${ACTUAL_SHA256}），已中止安装。"
    fi
    info "已通过 --sha256 完成完整性校验 (${ACTUAL_SHA256})"
  fi

  SUMS_PATH="${TMP_DIR}/SHA256SUMS.txt"
  if ! SUMS_HTTP_CODE="$(curl -sSL -o "${SUMS_PATH}" -w '%{http_code}' "${SUMS_URL}")"; then
    SUMS_HTTP_CODE="000"
  fi
  if [ "${SUMS_HTTP_CODE}" = "200" ] && [ -s "${SUMS_PATH}" ]; then
    REMOTE_SHA256="$(extract_sha256_from_sums "${SUMS_PATH}" "${ZIP_BASENAME}")"
    if [ -n "${REMOTE_SHA256}" ]; then
      validate_sha256 "${REMOTE_SHA256}"
      if [ "${ACTUAL_SHA256}" != "${REMOTE_SHA256}" ]; then
        fail "SHA-256 校验失败（远端 SHA256SUMS.txt 期望 ${REMOTE_SHA256}，实际 ${ACTUAL_SHA256}），已中止安装。"
      fi
      info "远端 SHA256SUMS.txt 完整性校验通过 (${ACTUAL_SHA256})"
    else
      info "提示：远端 SHA256SUMS.txt 未包含 ${ZIP_BASENAME} 记录，跳过远端摘要条目比对。"
    fi
  elif [ "${SUMS_HTTP_CODE}" = "404" ]; then
    info "提示：该版本 Release 未提供 SHA256SUMS.txt（HTTP 404），跳过远端摘要文件比对。"
  else
    if [ -z "${EXPECTED_SHA256}" ]; then
      fail "下载远端 SHA256SUMS.txt 失败（HTTP ${SUMS_HTTP_CODE}），为确保完整性已中止安装（如需显式指定摘要请传入 --sha256）。"
    fi
  fi
fi

UNPACK_DIR="${TMP_DIR}/unpack"
mkdir -p "${UNPACK_DIR}"
info "正在解压应用包..."
ditto -x -k "${ZIP_PATH}" "${UNPACK_DIR}"

STAGED_APP="${UNPACK_DIR}/AgentCrew.app"
STAGED_PLIST="${STAGED_APP}/Contents/Info.plist"
if [ ! -f "${STAGED_PLIST}" ]; then
  fail "压缩包结构无效：未找到 AgentCrew.app/Contents/Info.plist。"
fi

info "正在清除隔离属性并校验本地代码签名..."
xattr -cr "${STAGED_APP}"

if codesign --verify --deep --strict "${STAGED_APP}" >/dev/null 2>&1; then
  info "代码签名校验通过"
else
  info "正在补齐本地 Ad-hoc 捆绑代码签名..."
  codesign --force --deep --sign - "${STAGED_APP}"
  codesign --verify --deep --strict "${STAGED_APP}"
  info "本地 Ad-hoc 捆绑签名已修复并通过严格校验"
fi

BUNDLE_VERSION="$(/usr/libexec/PlistBuddy -c "Print :CFBundleShortVersionString" "${STAGED_PLIST}" 2>/dev/null || true)"
if [ -n "${BUNDLE_VERSION}" ]; then
  VERSION="${BUNDLE_VERSION}"
fi

if [ ! -d "${INSTALL_DIR}" ]; then
  if ! mkdir -p "${INSTALL_DIR}" 2>/dev/null; then
    info "创建目标目录 ${INSTALL_DIR} 需要管理员权限，请输入本机密码（sudo）："
    sudo mkdir -p "${INSTALL_DIR}"
  fi
fi

RESOLVED_INSTALL_DIR="$(cd "${INSTALL_DIR}" && pwd)"
if [ -z "${RESOLVED_INSTALL_DIR}" ] || [ "${RESOLVED_INSTALL_DIR}" = "/" ]; then
  fail "解析后的安装目录不合法：${RESOLVED_INSTALL_DIR:-<空>}"
fi

DEST_APP="${RESOLVED_INSTALL_DIR}/AgentCrew.app"
NEED_SUDO=0
if [ ! -w "${RESOLVED_INSTALL_DIR}" ]; then
  NEED_SUDO=1
elif [ -e "${DEST_APP}" ] && [ ! -w "${DEST_APP}" ]; then
  NEED_SUDO=1
fi

if [ "${NEED_SUDO}" -eq 0 ]; then
  rm -rf "${DEST_APP}"
  ditto "${STAGED_APP}" "${DEST_APP}"
  xattr -cr "${DEST_APP}"
else
  info "写入 ${RESOLVED_INSTALL_DIR} 需要管理员权限，请输入本机密码（sudo）："
  sudo rm -rf "${DEST_APP}"
  sudo ditto "${STAGED_APP}" "${DEST_APP}"
  sudo xattr -cr "${DEST_APP}"
fi

info "AgentCrew ${VERSION:+v${VERSION} }已成功安装至: ${DEST_APP}"

if [ "${NO_OPEN}" -eq 0 ]; then
  info "正在启动 AgentCrew..."
  open "${DEST_APP}"
fi
