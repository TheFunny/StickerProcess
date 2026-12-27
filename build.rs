fn main() {
    // 翻译文件通过 proc-macro 在编译期嵌入；显式声明依赖，避免命中 CI target 缓存或本地增量编译时复用旧文案。
    println!("cargo:rerun-if-changed=locales");

    // ffmpeg 静态链接仅桌面 target 需要；web（wasm）构建跳过全部 libav 链接。
    let desktop = std::env::var("CARGO_FEATURE_DESKTOP").is_ok();
    if !desktop {
        println!("cargo:rustc-check-cfg=cfg(feature, values(\"desktop\"))");
        return;
    }

    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("windows") => configure_windows(),
        Ok("macos") => configure_macos(),
        _ => {}
    }
}

fn configure_macos() {
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    println!("cargo:rerun-if-env-changed=FFMPEG_STATIC");

    // 本地开发（动态链接）：不设置 FFMPEG_STATIC 时交由 ffmpeg-sys-the-third
    // 通过 pkg-config（或 FFMPEG_DIR 下的 dylib）自动链接 Homebrew ffmpeg。
    let is_static =
        std::env::var("FFMPEG_STATIC").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if !is_static {
        return;
    }

    let ffmpeg_dir = std::env::var("FFMPEG_DIR").unwrap_or_else(|_| {
        panic!("macOS 静态构建需设置 FFMPEG_DIR（含 lib/libavcodec.a 等静态库）");
    });
    let lib_dir = std::path::Path::new(&ffmpeg_dir).join("lib");
    if !lib_dir.is_dir() {
        panic!("FFMPEG_DIR 无效：{ffmpeg_dir} 下不存在 lib/ 目录");
    }
    println!("cargo:rustc-link-search=native={}", lib_dir.display());

    // 静态 libvpx（如存在于 FFMPEG_DIR/lib）及系统压缩/编码转换库
    if lib_dir.join("libvpx.a").is_file() {
        println!("cargo:rustc-link-lib=static=vpx");
    }
    for lib in ["iconv", "z", "bz2"] {
        println!("cargo:rustc-link-lib={lib}");
    }
}

fn configure_windows() {
    // 静态 CRT（-C target-feature=+crt-static）下主程序与 vcpkg x64-windows-static
    // 均链接 /MT（LIBCMT），须保留 LIBCMT 仅屏蔽误引的动态/调试 CRT；
    // 未启用静态 CRT 的本地开发回退仍沿用原屏蔽规则，避免 /MT 静态库与 /MD 冲突。
    let crt_static = std::env::var("CARGO_CFG_TARGET_FEATURE")
        .unwrap_or_default()
        .split(',')
        .any(|f| f == "crt-static");
    if crt_static {
        println!("cargo:rustc-link-arg=/NODEFAULTLIB:LIBCMTD");
        println!("cargo:rustc-link-arg=/NODEFAULTLIB:MSVCRT");
        println!("cargo:rustc-link-arg=/NODEFAULTLIB:MSVCRTD");
    } else {
        println!("cargo:rustc-link-arg=/NODEFAULTLIB:LIBCMTD");
        println!("cargo:rustc-link-arg=/NODEFAULTLIB:LIBCMT");
        println!("cargo:rustc-link-arg=/NODEFAULTLIB:MSVCRTD");
    }
    // ffmpeg 库目录解析顺序：FFMPEG_DIR 显式指定 → VCPKG_ROOT 推导
    // （installed/<triplet>，triplet 取 VCPKG_DEFAULT_TRIPLET 或默认
    // x64-windows-static——本工程静态链接目标）。两者都缺 → 明确报错。
    let ffmpeg_dir = match std::env::var("FFMPEG_DIR") {
        Ok(dir) => dir,
        Err(_) => {
            let triplet = std::env::var("VCPKG_DEFAULT_TRIPLET")
                .unwrap_or_else(|_| "x64-windows-static".into());
            let derived =
                std::env::var("VCPKG_ROOT").map(|root| format!("{root}/installed/{triplet}"));
            match derived {
                Ok(dir) if std::path::Path::new(&dir).join("lib").is_dir() => {
                    println!(
                        "cargo:warning=FFMPEG_DIR 未设置，使用 VCPKG_ROOT 推导的库目录（信息性提示）: {dir}"
                    );
                    dir
                }
                _ => panic!(
                    "找不到 ffmpeg 静态库：请设置 FFMPEG_DIR（含 lib/*.lib 的安装根目录，\
                     如 D:\\Tools\\vcpkg\\installed\\x64-windows-static）\
                     或 VCPKG_ROOT（vcpkg 根目录，自动推导 installed/<triplet>）。\
                     搭建方法见 docs/E6_INPROCESS_RESEARCH.md §7"
                ),
            }
        }
    };
    if !std::path::Path::new(&ffmpeg_dir).join("lib").is_dir() {
        panic!("FFMPEG_DIR 无效：{ffmpeg_dir} 下不存在 lib/ 目录（需要 avcodec.lib 等静态库）");
    }
    println!("cargo:rustc-link-search=native={ffmpeg_dir}/lib");

    // vfwcap（avdevice）依赖 avicap32，Windows SDK 不带其导入库。
    let out_dir = std::env::var("OUT_DIR").unwrap();
    generate_avicap32_import_lib(&out_dir);
    println!("cargo:rustc-link-search=native={out_dir}");

    // ffmpeg-sys 的 EXTRALIBS 透传只在 --features build 路径生效，
    // FFMPEG_DIR 路径需手动补齐 vpx 与 avdevice 的全部系统依赖。
    for lib in [
        "vpx", "strmiids", "mfuuid", "uuid", "winmm", "ws2_32", "secur32", "bcrypt", "user32",
        "avicap32", "msvfw32", "gdi32", "oleaut32", "shlwapi", "psapi", "ncrypt", "crypt32", "zs",
    ] {
        println!("cargo:rustc-link-lib=static={lib}");
    }
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    // VCPKG 推导路径同样反缓存：改了 root/triplet 必须重跑脚本
    println!("cargo:rerun-if-env-changed=VCPKG_ROOT");
    println!("cargo:rerun-if-env-changed=VCPKG_DEFAULT_TRIPLET");
}

/// 目录名字典序 ≠ 版本序（"14.39" > "14.100" 字典序成立，版本相反）——按数字段比。
fn version_key(name: &str) -> Vec<u32> {
    name.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

/// 用 MSVC lib.exe 从 .def 生成 avicap32 导入库。
/// def 文件仅列出 vfwcap 实际引用的两个符号（capCreateCaptureWindowA /
/// capGetDriverDescriptionA），与 SDK 官方导入库语义一致。
fn generate_avicap32_import_lib(out_dir: &str) {
    let manifest = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("build/avicap32.def");
    let lib_path = std::path::Path::new(out_dir).join("avicap32.lib");
    if lib_path.exists() {
        return; // 已生成，跳过
    }
    // 定位 lib.exe：VSWHERE 找最新 VS 安装
    let vswhere = r"C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe";
    let vs_root = match std::process::Command::new(vswhere)
        .args(["-latest", "-property", "installationPath"])
        .output()
    {
        Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Err(e) => panic!("vswhere failed: {e}"),
    };
    if vs_root.is_empty() {
        panic!("vswhere returned empty path: MSVC 2022 required for static ffmpeg build");
    }
    let msvc_root = std::path::Path::new(&vs_root).join("VC/Tools/MSVC");
    let toolset = std::fs::read_dir(&msvc_root)
        .ok()
        .and_then(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.chars().next().is_some_and(|c| c.is_ascii_digit()))
                .max_by_key(|n| version_key(n))
        })
        .unwrap_or_else(|| panic!("no MSVC toolset found under {}", msvc_root.display()));
    let lib_exe = msvc_root.join(toolset).join("bin/Hostx64/x64/lib.exe");
    let status = std::process::Command::new(&lib_exe)
        .args([
            format!("/def:{}", manifest.display()),
            "/machine:x64".to_string(),
            format!("/out:{}", lib_path.display()),
        ])
        .status()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", lib_exe.display()));
    if !status.success() || !lib_path.exists() {
        panic!("lib.exe failed to generate avicap32.lib");
    }
}
