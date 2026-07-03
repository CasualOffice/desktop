#!/usr/bin/env bash
# Build the Casual PDF editor bundle for the desktop shell.
#
# The editor repo (github.com/CasualOffice/pdf) is checked out in-tree as `pdf/`
# (gitignored, like docx/ and sheets/). Its apps/web is a Vite + React app.
# Unlike sheets there is NO Univer fork to compile — the @casualoffice/pdf SDK
# is consumed as workspace source, so a plain `pnpm install` + `vite build`
# suffices. The only extra step a clean checkout needs is initializing the
# design-system submodule (linked into the workspace via pnpm overrides).
#
# Node 22+ is required (matches the editor repo's CI). The web app is built with
# base `./` (via the vite.config `PAGES_BASE` hook) so the bundled asset URLs
# resolve under the `/pdf/` mount path in the shell, not the webview root — the
# same reason docx/sheets build with `--base=./`.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PDF="$ROOT/pdf"

if [[ ! -d "$PDF" ]]; then
  echo "error: pdf editor checkout missing at $PDF" >&2
  echo "       git clone git@github.com:CasualOffice/pdf.git \"$PDF\"" >&2
  exit 1
fi

# --- Node 22 via nvm, if available ------------------------------------------
export NVM_DIR="${NVM_DIR:-$HOME/.nvm}"
if [ -s "$NVM_DIR/nvm.sh" ]; then
  # shellcheck disable=SC1091
  . "$NVM_DIR/nvm.sh"
  nvm use 22 >/dev/null 2>&1 || nvm install 22 >/dev/null 2>&1 || true
fi

node_major="$(node -p 'process.versions.node.split(".")[0]')"
if [ "$node_major" -lt 22 ]; then
  echo "error: pdf build needs Node >= 22 (have $(node -v))." >&2
  exit 1
fi

corepack enable >/dev/null 2>&1 || true

cd "$PDF"
echo "==> init submodule: vendor/design-system"
git submodule update --init vendor/design-system

echo "==> install workspace"
pnpm install --no-frozen-lockfile

echo "==> build web app (base=./ for the /pdf/ mount)"
PAGES_BASE=./ pnpm -C apps/web run build

echo "==> pdf editor built: $PDF/apps/web/dist"
