#!/usr/bin/env bash
# 取回 CI 构建的 macOS arm64 静态 ffmpeg，解包到 ffmpeg-dist/ 当 FFMPEG_DIR。
#
# 由 https://github.com/TheFunny/ffmpeg-static-mac 的 "Build static ffmpeg (macOS arm64)"
# workflow 构建（ffmpeg n9.1 + libvpx 1.16.0[highbitdepth]，纯 LGPL/BSD 裁剪构建，
# 10-bit / alpha VP9 冒烟通过才发 Release）。**这个脚本是 macOS 静态包版本的唯一出处**：
# 升级 = 改下面的 TAG 与 SHA256（新 Release 的 SHA256SUMS.txt 里抄），
# release-desktop.yml / ci.yml 与本地开发共用。
#
# 用法：在仓库根跑 `bash scripts/fetch-ffmpeg-static-mac.sh`（默认写 ffmpeg-dist/），
# 或 `bash scripts/fetch-ffmpeg-static-mac.sh <目录>`。
set -euo pipefail

TAG="ffmpeg-static-mac-v1"
SHA256="3f6cb9059cd231160bf27df75de7ae14e60a55378d93c37bb09c36eb97bbf500"

dest="${1:-ffmpeg-dist}"
tarball="ffmpeg-static-arm64-mac.tar.xz"
url="https://github.com/TheFunny/ffmpeg-static-mac/releases/download/$TAG/$tarball"

if ! curl -fsSL --retry 3 --retry-delay 2 "$url" > "$tarball"; then
  rm -f "$tarball"
  echo "download failed: $url" >&2
  exit 1
fi

if command -v shasum >/dev/null 2>&1; then
  got=$(shasum -a 256 "$tarball" | cut -d' ' -f1)
else
  got=$(sha256sum "$tarball" | cut -d' ' -f1)
fi

if [ "$got" != "$SHA256" ]; then
  rm -f "$tarball"
  echo "sha256 mismatch for $tarball" >&2
  echo "  got      $got" >&2
  echo "  expected $SHA256" >&2
  exit 1
fi

mkdir -p "$dest"
tar -xJf "$tarball" -C "$dest"
rm -f "$tarball"

if [ ! -f "$dest/lib/libavcodec.a" ] || [ ! -f "$dest/lib/libvpx.a" ]; then
  echo "unexpected package layout: $dest/lib/libavcodec.a or libvpx.a is missing" >&2
  exit 1
fi
echo "ffmpeg static $TAG ok: $(du -sh "$dest" | cut -f1) in $dest (set FFMPEG_DIR and FFMPEG_STATIC=1)"
