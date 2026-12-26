set shell := ["bash", "-euo", "pipefail", "-c"]

# 列出全部可用任务
default:
    @just --list

# 格式化全部 Rust 代码
fmt:
    cargo fmt --all

# 检查 Rust 代码格式（同 CI）
fmt-check:
    cargo fmt --all -- --check

# 桌面端 clippy（自动探测仓库内 ffmpeg-dist/ 静态库）
clippy-desktop:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -z "${FFMPEG_DIR:-}" ] && [ -d "$PWD/ffmpeg-dist/lib" ]; then
      export FFMPEG_DIR="$PWD/ffmpeg-dist"
      if [ -f "$FFMPEG_DIR/lib/libavcodec.a" ]; then
        export FFMPEG_STATIC=1
      fi
    fi
    cargo clippy --locked --bins -- -D warnings
    cargo clippy --locked --tests -- -D warnings

# Web 端（wasm32）clippy + 测试编译检查（同 CI）
clippy-web:
    cargo clippy --locked --bins --target wasm32-unknown-unknown --no-default-features --features web -- -D warnings
    cargo clippy --locked --tests --target wasm32-unknown-unknown --no-default-features --features web -- -D warnings
    cargo test --locked --target wasm32-unknown-unknown --no-default-features --features web --no-run

# 双端 clippy 零告警检查
clippy: clippy-desktop clippy-web

# 运行桌面端 Rust 单元测试（自动探测仓库内 ffmpeg-dist/）
test-rust:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -z "${FFMPEG_DIR:-}" ] && [ -d "$PWD/ffmpeg-dist/lib" ]; then
      export FFMPEG_DIR="$PWD/ffmpeg-dist"
      if [ -f "$FFMPEG_DIR/lib/libavcodec.a" ]; then
        export FFMPEG_STATIC=1
      fi
    fi
    cargo test --locked

# 运行 Web JS 胶水与 SW 单元测试
test-js:
    node --test assets/*.test.js

# 运行全部单元测试（Rust + JS）
test: test-rust test-js

# 提交前完整自检（等价本地 CI 门禁）
check: fmt-check clippy test

# 下载预构建依赖与工具
fetch-ffmpeg-mac:
    bash scripts/fetch-ffmpeg-static-mac.sh

fetch-ffmpeg-win:
    bash scripts/fetch-ffmpeg-static.sh

fetch-ffmpeg-core:
    bash scripts/fetch-ffmpeg-core.sh

install-dx:
    bash scripts/install-dx.sh

# 构建并组装 Web 发布包（默认适配 GitHub Pages 子路径）
web-build base_path="/StickerProcess/":
    dx build --platform web --release --base-path {{base_path}}
    bash scripts/assemble-web.sh web-dist --inject-meta

# 端到端无头 Chrome Web 冒烟测试
web-e2e: web-build
    bash scripts/smoke-web.sh web-dist

# 打包 macOS .app 与 .dmg（静态 ffmpeg + libLLVM 路径修正）
mac-bundle:
    #!/usr/bin/env bash
    set -euo pipefail
    export FFMPEG_DIR="${FFMPEG_DIR:-$PWD/ffmpeg-dist}"
    export FFMPEG_STATIC=1
    export DYLD_FALLBACK_LIBRARY_PATH="$(rustc --print sysroot)/lib"
    dx bundle --platform macos --package-types macos --package-types dmg --release
