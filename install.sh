#!/usr/bin/env bash
set -euo pipefail

REPO="LEFTX1/antigravity-conversation-monitor"
BRANCH="main"
TAR_URL="https://github.com/${REPO}/archive/refs/heads/${BRANCH}.tar.gz"
TARGET_DIR="${HOME}/.gemini/config/plugins/conversation-monitor"
TMP_DIR="$(mktemp -d)"

cleanup() {
  rm -rf "${TMP_DIR}"
}
trap cleanup EXIT

echo "==> Installing Antigravity Conversation Monitor (对话状态监控)..."

if command -v curl >/dev/null 2>&1; then
  curl -fsSL "${TAR_URL}" -o "${TMP_DIR}/plugin.tar.gz"
  tar -xzf "${TMP_DIR}/plugin.tar.gz" -C "${TMP_DIR}"
elif command -v git >/dev/null 2>&1; then
  git clone --depth 1 --branch "${BRANCH}" "https://github.com/${REPO}.git" "${TMP_DIR}/repo"
else
  echo "Error: requires curl or git to download the plugin." >&2
  exit 1
fi

SRC_DIR="$(find "${TMP_DIR}" -mindepth 1 -maxdepth 1 -type d | head -n 1)"
if [ -z "${SRC_DIR}" ] || [ ! -f "${SRC_DIR}/plugin.json" ]; then
  echo "Error: plugin.json not found in downloaded package." >&2
  exit 1
fi

mkdir -p "${TARGET_DIR}"

for f in plugin.json README.md CHANGELOG.md LICENSE requirements.txt pyproject.toml mcp_config.json hooks.json; do
  if [ -f "${SRC_DIR}/${f}" ]; then
    cp -f "${SRC_DIR}/${f}" "${TARGET_DIR}/${f}"
  fi
done

for d in assets scripts skills ui; do
  if [ -d "${SRC_DIR}/${d}" ]; then
    rm -rf "${TARGET_DIR:?}/${d}"
    cp -R "${SRC_DIR}/${d}" "${TARGET_DIR}/${d}"
  fi
done

echo "    Installed plugin files to: ${TARGET_DIR}"

REFRESHED=0
if [ -n "${ANTIGRAVITY_LS_ADDRESS:-}" ] && [ -n "${ANTIGRAVITY_CSRF_TOKEN:-}" ] && command -v curl >/dev/null 2>&1; then
  LS_ADDR="${ANTIGRAVITY_LS_ADDRESS/localhost:/127.0.0.1:}"
  if curl -sf --max-time 3 -H "Content-Type: application/json" -H "x-codeium-csrf-token: ${ANTIGRAVITY_CSRF_TOKEN}" -d '{"serverName":"conversation-monitor_status"}' "http://${LS_ADDR}/exa.language_server_pb.LanguageServerService/RefreshMcpServers" >/dev/null 2>&1; then
    REFRESHED=1
    echo "    Triggered Antigravity MCP hot-reload (conversation-monitor_status)."
  fi
fi

PY_BIN=""
if command -v python3 >/dev/null 2>&1; then
  PY_BIN="python3"
elif command -v python >/dev/null 2>&1; then
  PY_BIN="python"
fi

if [ -n "${PY_BIN}" ]; then
  if ! "${PY_BIN}" -c "import mcp" >/dev/null 2>&1; then
    echo "    Installing Python dependency: mcp ..."
    if ! "${PY_BIN}" -m pip install -q -r "${TARGET_DIR}/requirements.txt"; then
      echo "Warning: Failed to auto-install 'mcp'. Please run: ${PY_BIN} -m pip install mcp" >&2
    fi
  else
    echo "    Python dependency 'mcp' already installed."
  fi
else
  echo "Warning: Python 3.10+ not found in PATH. Please install Python and run: pip install mcp" >&2
fi

echo ""
echo "Done! Next steps / 下一步："
if [ "${REFRESHED}" -eq 1 ]; then
  echo "  1. MCP server reloaded automatically; reopen '对话状态监控' panel if it is currently open."
else
  echo "  1. Restart Antigravity (or toggle the plugin in Customizations > Installed)."
fi
echo "  2. Ask Antigravity: '打开对话状态监控面板' or open '对话状态监控' from the sidebar."
echo "  3. Existing local state (if any) was preserved."
