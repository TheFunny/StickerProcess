#!/usr/bin/env bash
# 下载并安装钉死版本的 dioxus-cli (`dx`) 预编译二进制，并逐份校验官方 SHA-256。
#
# **本脚本是 dx CLI 版本与全平台 SHA-256 的唯一出处**：
# 升级 dx = 改下面的 VERSION / EXPECTED_VERSION 与各平台 SHA256（来自
# https://github.com/dioxuslabs/dioxus/releases/tag/v<VERSION> 的 *.sha256），
# CI、Pages 部署、桌面发版与本地开发共用。
#
# 用法：bash scripts/install-dx.sh [安装目录，默认 ${CARGO_HOME:-$HOME/.cargo}/bin]
set -euo pipefail

VERSION="0.7.10"
EXPECTED_VERSION="dioxus 0.7.10 (57d6794)"

dest="${1:-${CARGO_HOME:-$HOME/.cargo}/bin}"
if command -v cygpath >/dev/null 2>&1; then
  dest="$(cygpath -u "$dest")"
fi
os="$(uname -s)"
arch="$(uname -m)"

case "$os:$arch" in
  Linux:x86_64)
    asset="dx-x86_64-unknown-linux-gnu.tar.gz"
    sha="4363e4ed2a3f1eb7f4d38d2d59aed59ce43271c44c16b425e92c89a64761fbe7"
    ;;
  Linux:aarch64 | Linux:arm64)
    asset="dx-aarch64-unknown-linux-gnu.tar.gz"
    sha="8f1a17d3218700ffbe15e6540d936a178b2556fc801121a31082e3ba4ab9ef55"
    ;;
  Darwin:arm64 | Darwin:aarch64)
    asset="dx-aarch64-apple-darwin.tar.gz"
    sha="342c92bc33dca60dadd725ed5e249923f049ae2e1e50b7477f4968d56695b425"
    ;;
  Darwin:x86_64)
    asset="dx-x86_64-apple-darwin.tar.gz"
    sha="e3edbba285fa23a834aa7ceb558c9d8088cb3fbdcb48fb8c619532ed4d91cab7"
    ;;
  MINGW*:x86_64 | MSYS*:x86_64 | CYGWIN*:x86_64 | Windows_NT:x86_64 | Windows_NT:AMD64)
    asset="dx-x86_64-pc-windows-msvc.zip"
    sha="45eb4f87b7f86fdba8508ee7e0ef1f9e13cf8f2ffcc6a2d5858d0e8ea7dd1531"
    ;;
  MINGW*:aarch64 | MINGW*:arm64 | MSYS*:aarch64 | MSYS*:arm64 | CYGWIN*:aarch64 | Windows_NT:ARM64)
    asset="dx-aarch64-pc-windows-msvc.zip"
    sha="77e807cc7e5e036b3283186efd13fc2c2501f085ef93aaf817fd1728392f29a3"
    ;;
  *)
    echo "unsupported platform for prebuilt dx: $os/$arch" >&2
    exit 1
    ;;
esac

url="https://github.com/dioxuslabs/dioxus/releases/download/v${VERSION}/${asset}"
# 使用相对路径临时文件并由 shell 重定向写入：Windows 下原生 curl 认不出 MSYS 路径
tmp=".dx-download-$$-${asset}"
trap 'rm -f "$tmp"' EXIT

if ! curl -fsSL --retry 3 --retry-delay 2 "$url" > "$tmp"; then
  echo "download failed: $url" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  got="$(sha256sum "$tmp" | cut -d' ' -f1)"
elif command -v shasum >/dev/null 2>&1; then
  got="$(shasum -a 256 "$tmp" | cut -d' ' -f1)"
else
  echo "neither sha256sum nor shasum found" >&2
  exit 1
fi

if [ "$got" != "$sha" ]; then
  echo "sha256 mismatch for $asset" >&2
  echo "  got      $got" >&2
  echo "  expected $sha" >&2
  exit 1
fi

mkdir -p "$dest"
case "$asset" in
  *.tar.gz)
    tar -xzf "$tmp" -C "$dest"
    ;;
  *.zip)
    if command -v unzip >/dev/null 2>&1; then
      unzip -o "$tmp" -d "$dest"
    else
      dest_native="$dest"
      if command -v cygpath >/dev/null 2>&1; then
        dest_native="$(cygpath -w "$dest")"
      fi
      if command -v 7z >/dev/null 2>&1; then
        7z x -y "-o$dest_native" "$tmp" >/dev/null
      elif command -v pwsh >/dev/null 2>&1 || command -v powershell.exe >/dev/null 2>&1; then
        ps="$(command -v pwsh || command -v powershell.exe)"
        "$ps" -NoProfile -NonInteractive -Command "Expand-Archive -LiteralPath '$tmp' -DestinationPath '$dest_native' -Force"
      else
        tar -xf "$tmp" -C "$dest_native"
      fi
    fi
    ;;
esac

actual="$("$dest/dx" --version | tr -d '\r')"
if [ "$actual" != "$EXPECTED_VERSION" ]; then
  echo "unexpected dx version: got '$actual', expected '$EXPECTED_VERSION'" >&2
  exit 1
fi
echo "installed $actual to $dest"
