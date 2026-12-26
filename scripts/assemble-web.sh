#!/usr/bin/env bash
# 组装 Web 发布产物目录：拷贝 dx 输出 + 项目运行时 assets/ + 404.html，
# 可选注入静态 head meta（OG / description / manifest，供不执行 JS 的爬虫读取）。
#
# **本脚本是 Web 运行时资产清单与静态 head 注入的唯一出处**，
# CI E2E、GitHub Pages 部署与本地开发共用，避免各处手写 cp 清单漂移。
#
# 用法：
#   bash scripts/assemble-web.sh [输出目录，默认 web-dist] \
#     [--profile release|debug] [--source <dx public 目录>] [--inject-meta]
set -euo pipefail

out="web-dist"
profile="release"
source_dir=""
inject_meta=0

while [ $# -gt 0 ]; do
  case "$1" in
    --profile)
      profile="${2:?missing value for --profile}"
      shift 2
      ;;
    --source)
      source_dir="${2:?missing value for --source}"
      shift 2
      ;;
    --inject-meta)
      inject_meta=1
      shift
      ;;
    -h | --help)
      sed -n '2,10p' "$0"
      exit 0
      ;;
    --*)
      echo "unknown option: $1" >&2
      exit 1
      ;;
    *)
      out="$1"
      shift
      ;;
  esac
done

if [ -z "$source_dir" ]; then
  source_dir="target/dx/StickerProcess/${profile}/web/public"
fi

if [ ! -f "$source_dir/index.html" ]; then
  echo "missing $source_dir/index.html (run dx build --platform web --${profile} first)" >&2
  exit 1
fi

WEB_ASSETS=(
  ffmpeg.js
  814.ffmpeg.js
  ffmpeg-core-st.js
  ffmpeg-core-st.wasm
  ffmpeg-engine.js
  webcodecs-engine.js
  webm-muxer.js
  favicon.png
  og-image.png
  manifest.webmanifest
  sw.js
)

for name in "${WEB_ASSETS[@]}"; do
  if [ ! -f "assets/$name" ]; then
    echo "missing assets/$name (if ffmpeg-core-st.*, run: bash scripts/fetch-ffmpeg-core.sh)" >&2
    exit 1
  fi
done

same_dir=0
if [ -d "$out" ] && [ "$(cd "$source_dir" && pwd -P)" = "$(cd "$out" && pwd -P)" ]; then
  same_dir=1
fi

if [ "$same_dir" -eq 0 ]; then
  rm -rf "$out"
  mkdir -p "$out"
  cp -r "$source_dir/." "$out/"
fi

for name in "${WEB_ASSETS[@]}"; do
  cp "assets/$name" "$out/$name"
done

# GitHub Pages 无 SPA fallback，404.html 兜底
cp "$out/index.html" "$out/404.html"

if [ "$inject_meta" -eq 1 ]; then
  # 分享爬虫（Discord/Telegram）不执行 JS——dx 0.7.10 不支持自定义 index
  # 模板，构建后注入静态 description/OG/manifest 到 head（App rsx 的 document::Meta
  # 管运行时/桌面，静态这份管爬虫；og:url/og:image 需绝对 URL）。
  python3 - "$out/index.html" "$out/404.html" <<'PY'
import pathlib, sys

meta = (
    '<meta name="description" content="Convert images and videos into Telegram stickers — right in your browser, nothing uploaded.">\n'
    '    <link rel="manifest" href="manifest.webmanifest">\n'
    '    <meta name="theme-color" content="#3b82f6">\n'
    '    <meta property="og:title" content="Sticker Process">\n'
    '    <meta property="og:description" content="Image/video to Telegram sticker converter running fully client-side (WASM).">\n'
    '    <meta property="og:type" content="website">\n'
    '    <meta property="og:url" content="https://thefunny.github.io/StickerProcess/">\n'
    '    <meta property="og:image" content="https://thefunny.github.io/StickerProcess/og-image.png">'
)

for p in map(pathlib.Path, sys.argv[1:]):
    s = p.read_text(encoding="utf-8")
    if "</head>" not in s:
        sys.exit(f"missing </head> in {p}")
    if 'rel="manifest"' not in s:
        p.write_text(s.replace("</head>", meta + "\n    </head>", 1), encoding="utf-8")
PY
fi

echo "assembled web artifact in $out (${#WEB_ASSETS[@]} assets, inject_meta=$inject_meta)"
