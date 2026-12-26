#!/usr/bin/env bash
# End-to-end smoke test for the built Pages artifact in a real headless Chrome.
set -euo pipefail

artifact="${1:-web-dist}"
shift || true

[[ -f "$artifact/index.html" ]] || {
  echo "missing $artifact/index.html" >&2
  exit 1
}

exec node "$(dirname "$0")/smoke-web-e2e.mjs" "$artifact" --base-path /StickerProcess/ --require-ffmpeg-core "$@"
