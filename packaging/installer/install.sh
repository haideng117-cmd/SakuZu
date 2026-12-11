#!/usr/bin/env bash
set -euo pipefail

REPO="${SAKUZU_REPO:-haideng117-cmd/SakuZu}"
TAG="${SAKUZU_TAG:-latest}"
INSTALL_DIR="${SAKUZU_DIR:-$HOME/.sakuzu}"

echo "========================================"
echo "  SakuZu macOS セットアップ / アップデータ"
echo "========================================"

ARCH="$(uname -m)"
if [[ "$ARCH" == "arm64" ]]; then
  ARCH_PAT="macos-arm64"
else
  ARCH_PAT="macos-x86_64"
fi

if [[ "$TAG" == "latest" ]]; then
  API_URL="https://api.github.com/repos/${REPO}/releases/latest"
else
  API_URL="https://api.github.com/repos/${REPO}/releases/tags/${TAG}"
fi

echo "[1/4] 最新リリース情報を取得中 (${REPO}, ${ARCH_PAT})..."
RELEASE_JSON="$(curl -fsSL -H "User-Agent: SakuZu-Installer" "$API_URL")"
DOWNLOAD_URL="$(echo "$RELEASE_JSON" | grep -Eo "https://[^\"]*(SakuZu|cadcraft-jww)-${ARCH_PAT}\.zip" | head -n 1)"

if [[ -z "$DOWNLOAD_URL" ]]; then
  echo "エラー: ${ARCH_PAT} 用の ZIP アセットが見つかりませんでした。" >&2
  exit 1
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "[2/4] ダウンロード中..."
curl -fsSL -L -o "$TMP_DIR/sakuzu.zip" "$DOWNLOAD_URL"

echo "[3/4] 展開・配置中 (${INSTALL_DIR})..."
mkdir -p "$TMP_DIR/unzipped" "$INSTALL_DIR"
ditto -x -k "$TMP_DIR/sakuzu.zip" "$TMP_DIR/unzipped"

if [[ -d "$TMP_DIR/unzipped/CADCraft.app" ]]; then
  rm -rf "/Applications/CADCraft.app"
  cp -R "$TMP_DIR/unzipped/CADCraft.app" "/Applications/CADCraft.app"
  xattr -cr "/Applications/CADCraft.app" || true
  echo "  -> /Applications/CADCraft.app へ配置しました"
fi

if [[ -f "$TMP_DIR/unzipped/cadcraft-cli" ]]; then
  cp "$TMP_DIR/unzipped/cadcraft-cli" "$INSTALL_DIR/cadcraft-cli"
  chmod +x "$INSTALL_DIR/cadcraft-cli"
fi

if [[ -d "$TMP_DIR/unzipped/tools" ]]; then
  rm -rf "$INSTALL_DIR/tools"
  cp -R "$TMP_DIR/unzipped/tools" "$INSTALL_DIR/tools"
fi

for f in LICENSE-MIT LICENSE-APACHE NOTICE; do
  [[ -f "$TMP_DIR/unzipped/$f" ]] && cp "$TMP_DIR/unzipped/$f" "$INSTALL_DIR/$f"
done

echo "[4/4] Python 依存チェック..."
if command -v python3 >/dev/null 2>&1; then
  if ! python3 -c "import ezdxf, pymupdf" 2>/dev/null; then
    echo "  -> ezdxf / pymupdf をインストール中..."
    python3 -m pip install --user --quiet ezdxf pymupdf || true
  else
    echo "  -> Python 依存ライブラリ OK"
  fi
fi

echo ""
echo "セットアップ完了！"
echo "  アプリ     : /Applications/CADCraft.app"
echo "  CLI / 道具 : $INSTALL_DIR"
