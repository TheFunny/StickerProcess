//! 设置持久化（Phase B）。
//!
//! `Settings` 是全部可配置项的唯一事实源：桌面序列化为平台配置目录下的 `settings.toml`
//! （经 300ms 去抖 + 关窗兜底落盘），wasm 序列化为 JSON 即时写入 `localStorage`。
//! 读取失败/文件缺失一律回退默认值并记录日志。

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::path::PathBuf;

#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicU64, Ordering};

/// 输出目录可用性：红框与提示文案都从它派生（替代原来的 bool）。
/// 桌面专属——web 没有输出目录这一行。
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputDirState {
    /// 已存在（是否可写另算，见 `Settings::output_dir_writable`）。
    Ok,
    /// 不存在，但父目录在——开跑时自动创建。
    WillCreate,
    /// 父目录不存在，或路径上已经是个文件（建不出来）。
    Missing,
}

/// 界面主题模式（序列化为 `"system"` / `"light"` / `"dark"`；未知值反序列化时回落 `System`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

impl Theme {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn label(self, locale: &str) -> Cow<'static, str> {
        match self {
            Self::System => crate::i18n::tr!(locale, "theme.system"),
            Self::Light => crate::i18n::tr!(locale, "theme.light"),
            Self::Dark => crate::i18n::tr!(locale, "theme.dark"),
        }
    }
}

impl<'de> Deserialize<'de> for Theme {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "system" => Self::System,
            "light" => Self::Light,
            "dark" => Self::Dark,
            other => {
                log::warn!("unknown theme '{other}', reset to 'system'");
                Self::System
            }
        })
    }
}

/// 界面语言（序列化为 `"system"` / `"en"` / `"zh-CN"`；未知值反序列化时回落 `System`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub enum Language {
    #[default]
    #[serde(rename = "system")]
    System,
    #[serde(rename = "en")]
    En,
    #[serde(rename = "zh-CN")]
    ZhCn,
}

impl Language {
    pub const ALL: [Self; 3] = [Self::System, Self::En, Self::ZhCn];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::En => "en",
            Self::ZhCn => "zh-CN",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "system" => Some(Self::System),
            "en" => Some(Self::En),
            "zh-CN" => Some(Self::ZhCn),
            _ => None,
        }
    }

    /// 展示名：具体语言固定母语自称，避免切错语言后认不出来；`System` 随当前语言翻译。
    pub fn native_label(self, locale: &str) -> Cow<'static, str> {
        match self {
            Self::System => crate::i18n::tr!(locale, "language.system"),
            Self::En => Cow::Borrowed("English"),
            Self::ZhCn => Cow::Borrowed("简体中文"),
        }
    }

    /// 解析为 `rust-i18n` 实际查表使用的 locale 代码。
    pub fn resolve(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhCn => "zh-CN",
            Self::System => crate::i18n::detect_system_locale(),
        }
    }
}

impl<'de> Deserialize<'de> for Language {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "system" => Self::System,
            "en" => Self::En,
            "zh-CN" => Self::ZhCn,
            other => {
                log::warn!("unknown language '{other}', reset to 'system'");
                Self::System
            }
        })
    }
}

/// 输出大小上限（KB）范围，UI 输入与 `sanitize` 共用。
pub const MIN_MAX_SIZE_KB: u32 = 16;
pub const MAX_MAX_SIZE_KB: u32 = 102_400;
/// 重试次数上限，UI 输入与 `sanitize` 共用。
pub const MAX_RETRY_LIMIT: u8 = 10;
/// 超限重试收缩系数范围，UI 输入与 `sanitize` 共用。
pub const MIN_SHRINK_FACTOR: f64 = 0.05;
pub const MAX_SHRINK_FACTOR: f64 = 1.0;
/// 码率大小系数范围（与 `transcoder::MIN_SIZE_FACTOR` 同源，设置表与行内输入共用）。
pub const MIN_SIZE_FACTOR: f64 = crate::transcoder::MIN_SIZE_FACTOR;
pub const MAX_SIZE_FACTOR: f64 = 10.0;
/// 强制帧率上限（fps），UI 输入与 `sanitize` 共用。
pub const MAX_TARGET_FPS: f64 = 240.0;
/// 桌面端并行转码任务数范围，UI 输入与 `sanitize` 共用（Web 端恒为 1）。
pub const MIN_CONCURRENCY: u8 = 1;
pub const MAX_CONCURRENCY: u8 = 8;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// 输出目录；空串表示未设置（load 时回填为默认输出目录）。
    #[serde(default = "default_output_dir")]
    pub output_dir: String,
    /// 超限重试次数上限。
    #[serde(default = "default_max_retry")]
    pub max_retry: u8,
    /// 视频贴纸大小上限（KB）。
    #[serde(default = "default_video_max_size_kb")]
    pub video_max_size_kb: u32,
    /// 图片贴纸大小上限（KB）。
    #[serde(default = "default_image_max_size_kb")]
    pub image_max_size_kb: u32,
    /// 视频目标分辨率宽（px）；0 表示不限宽（与高同为 0 时保持原分辨率）。
    #[serde(default = "default_resolution")]
    pub video_width: u32,
    /// 视频目标分辨率高（px）；0 表示不限高（与宽同为 0 时保持原分辨率）。
    #[serde(default = "default_resolution")]
    pub video_height: u32,
    /// 图像目标分辨率宽（px）；0 表示不限宽（与高同为 0 时保持原分辨率）。
    #[serde(default = "default_resolution")]
    pub image_width: u32,
    /// 图像目标分辨率高（px）；0 表示不限高（与宽同为 0 时保持原分辨率）。
    #[serde(default = "default_resolution")]
    pub image_height: u32,
    /// 超限重试时的系数缩放：factor = factor / excess * retry_shrink_factor。
    #[serde(default = "default_retry_shrink_factor")]
    pub retry_shrink_factor: f64,
    /// 时长→默认系数表，区间固定：<1s, <2s, <3s, <5s, <8s, ≥8s。
    #[serde(default = "default_duration_factors")]
    pub duration_factors: [f64; 6],
    /// 强制输出帧率（fps）；0 表示跟随源/编码器自动。
    #[serde(default)]
    pub target_fps: f64,
    /// 主题：System / Light / Dark。
    #[serde(default)]
    pub theme: Theme,
    /// 界面语言：System（跟随系统）/ En / ZhCn。
    #[serde(default)]
    pub language: Language,
    /// 转码引擎（类型化枚举：sidecar / inprocess；非法值反序列化即失败，
    /// load 整体回退默认——不再需要 engine_valid + sanitize 双重校验）。
    #[serde(default)]
    pub engine: crate::transcoder::Engine,
    /// 产物文件名是否带上输入文件名（`输入名-时间戳.webm`）；默认 false = 只有时间戳。
    #[serde(default)]
    pub keep_input_name: bool,
    /// 是否给 webm 打时长补丁（Duration 覆写成 100 ms，绕过 Telegram 的时长检测）。
    /// 默认 true = 历史行为；serde 的 bool 默认是 false，老设置文件缺这个键会
    /// **静默关掉**补丁，故显式默认 true。
    #[serde(default = "default_true")]
    pub webm_duration_patch: bool,
    /// 桌面端并行转码任务数（1..=8，默认 2；Web 端始终串行）。
    #[serde(default = "default_concurrency")]
    pub concurrency: u8,
}

/// 分辨率非零下限（px）：防止 1px 等极端值触发编码器或 4:2:0 子采样异常。
pub const MIN_RESOLUTION: u32 = 16;
/// 分辨率上限（px）：覆盖 4K 并防止误填极大值导致 OOM。
pub const MAX_RESOLUTION: u32 = 4096;

/// 分辨率单边钳制：0 表示不限/原尺寸，非零钳制到 `MIN_RESOLUTION..=MAX_RESOLUTION`。
pub fn clamp_resolution(v: u32) -> u32 {
    if v == 0 {
        0
    } else {
        v.clamp(MIN_RESOLUTION, MAX_RESOLUTION)
    }
}

/// 分辨率展示串（空状态提示共用）："512×512" / "512×auto" / "auto×512" / "original"（按 locale 本地化）。
pub fn format_resolution(width: u32, height: u32, locale: &str) -> String {
    match (width, height) {
        (0, 0) => crate::i18n::tr!(locale, "common.original").into_owned(),
        (w, 0) => format!("{w}\u{00d7}{}", crate::i18n::tr!(locale, "common.auto")),
        (0, h) => format!("{}\u{00d7}{h}", crate::i18n::tr!(locale, "common.auto")),
        (w, h) => format!("{w}\u{00d7}{h}"),
    }
}

fn default_max_retry() -> u8 {
    3
}

fn default_video_max_size_kb() -> u32 {
    crate::transcoder::DEFAULT_VIDEO_MAX_SIZE_KB
}

fn default_image_max_size_kb() -> u32 {
    crate::transcoder::DEFAULT_IMAGE_MAX_SIZE_KB
}

fn default_resolution() -> u32 {
    crate::transcoder::DEFAULT_RESOLUTION
}

fn default_true() -> bool {
    true
}

fn default_concurrency() -> u8 {
    2
}

fn default_retry_shrink_factor() -> f64 {
    0.96
}

fn default_duration_factors() -> [f64; 6] {
    // 与 Transcoder::new / command.rs 常量同一份（原先三处各写一遍）
    crate::transcoder::DEFAULT_DURATION_FACTORS
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            output_dir: String::new(),
            max_retry: 3,
            video_max_size_kb: crate::transcoder::DEFAULT_VIDEO_MAX_SIZE_KB,
            image_max_size_kb: crate::transcoder::DEFAULT_IMAGE_MAX_SIZE_KB,
            video_width: default_resolution(),
            video_height: default_resolution(),
            image_width: default_resolution(),
            image_height: default_resolution(),
            retry_shrink_factor: default_retry_shrink_factor(),
            engine: crate::transcoder::Engine::default(),
            duration_factors: default_duration_factors(),
            target_fps: 0.0,
            theme: Theme::System,
            language: Language::System,
            keep_input_name: false,
            webm_duration_patch: true,
            concurrency: default_concurrency(),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
static WRITE_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 一键参数预设：快速切换 Telegram 常见贴纸规范，不改动输出目录、主题、语言与引擎。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Preset {
    pub id: &'static str,
    pub video_width: u32,
    pub video_height: u32,
    pub image_width: u32,
    pub image_height: u32,
    pub video_max_size_kb: u32,
    pub image_max_size_kb: u32,
    pub target_fps: f64,
    pub webm_duration_patch: bool,
}

impl Preset {
    pub fn label(&self, locale: &str) -> Cow<'static, str> {
        match self.id {
            "sticker" => crate::i18n::tr!(locale, "preset.sticker.label"),
            "emoji" => crate::i18n::tr!(locale, "preset.emoji.label"),
            _ => crate::i18n::tr!(locale, "preset.pack_icon.label"),
        }
    }

    pub fn hint(&self, locale: &str) -> Cow<'static, str> {
        match self.id {
            "sticker" => crate::i18n::tr!(locale, "preset.sticker.hint"),
            "emoji" => crate::i18n::tr!(locale, "preset.emoji.hint"),
            _ => crate::i18n::tr!(locale, "preset.pack_icon.hint"),
        }
    }
}

pub const PRESETS: [Preset; 3] = [
    Preset {
        id: "sticker",
        video_width: 512,
        video_height: 512,
        image_width: 512,
        image_height: 512,
        video_max_size_kb: 256,
        image_max_size_kb: 512,
        target_fps: 30.0,
        webm_duration_patch: true,
    },
    Preset {
        id: "emoji",
        video_width: 100,
        video_height: 100,
        image_width: 100,
        image_height: 100,
        video_max_size_kb: 256,
        image_max_size_kb: 512,
        target_fps: 30.0,
        webm_duration_patch: true,
    },
    Preset {
        id: "pack-icon",
        video_width: 100,
        video_height: 100,
        image_width: 100,
        image_height: 100,
        video_max_size_kb: 32,
        image_max_size_kb: 512,
        target_fps: 30.0,
        webm_duration_patch: true,
    },
];

impl Settings {
    /// 应用一键预设（保留输出目录、主题、引擎、重试与系数表）。
    pub fn apply_preset(&mut self, preset: &Preset) {
        self.video_width = preset.video_width;
        self.video_height = preset.video_height;
        self.image_width = preset.image_width;
        self.image_height = preset.image_height;
        self.video_max_size_kb = preset.video_max_size_kb;
        self.image_max_size_kb = preset.image_max_size_kb;
        self.target_fps = preset.target_fps;
        self.webm_duration_patch = preset.webm_duration_patch;
    }

    /// 当前设置是否与给定预设完全匹配（用于高亮当前激活预设）。
    pub fn matches_preset(&self, preset: &Preset) -> bool {
        self.video_width == preset.video_width
            && self.video_height == preset.video_height
            && self.image_width == preset.image_width
            && self.image_height == preset.image_height
            && self.video_max_size_kb == preset.video_max_size_kb
            && self.image_max_size_kb == preset.image_max_size_kb
            && (self.target_fps - preset.target_fps).abs() < 1e-6
            && self.webm_duration_patch == preset.webm_duration_patch
    }

    /// 输出目录状态（桌面）：UI 用它决定红框与提示。
    /// 只看存在性，不碰磁盘写——可写性要真正建文件才知道，见 `output_dir_writable`。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn output_dir_state(&self) -> OutputDirState {
        let trimmed = self.output_dir.trim();
        if trimmed.is_empty() {
            return OutputDirState::Missing;
        }
        let path = std::path::Path::new(trimmed);
        if path.is_dir() {
            return OutputDirState::Ok;
        }
        // 父目录在（含当前目录相对路径 parent == ""）、且路径本身没被别的东西占着 → 开跑时 create_dir 会成功
        match path.parent() {
            Some(parent)
                if (parent.as_os_str().is_empty() || parent.is_dir()) && !path.exists() =>
            {
                OutputDirState::WillCreate
            }
            _ => OutputDirState::Missing,
        }
    }

    /// 真正建/删一个临时文件确认可写。
    /// 只读目录与 ACL 拒绝在 `is_dir()` 上都是"正常"，只有写一次才知道——但这是有
    /// 副作用的 syscall，**别放进每键一次的渲染路径**：仅失焦与开跑前调用。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn output_dir_writable(&self) -> bool {
        let dir = std::path::Path::new(self.output_dir.trim());
        if !dir.is_dir() {
            return false;
        }
        let seq = WRITE_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let probe = dir.join(format!(
            ".stickerprocess_write_test.{}.{seq}",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
        {
            Ok(_) => {
                let _ = std::fs::remove_file(probe);
                true
            }
            Err(_) => false,
        }
    }

    pub fn video_max_size(&self) -> u64 {
        u64::from(self.video_max_size_kb) * 1024
    }

    pub fn image_max_size(&self) -> u64 {
        u64::from(self.image_max_size_kb) * 1024
    }
}

// ---- 持久化（按平台拆分，签名一致）----
// 桌面：%APPDATA%/StickerProcess/settings.toml（toml 格式，用户已有文件）
// wasm：localStorage key "StickerProcess.settings"（JSON 格式，体积小无转义负担）

#[cfg(target_os = "windows")]
fn config_path() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(|base| {
            PathBuf::from(base)
                .join("StickerProcess")
                .join("settings.toml")
        })
        .unwrap_or_else(|| PathBuf::from("settings.toml"))
}

#[cfg(target_os = "macos")]
fn config_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("StickerProcess")
                .join("settings.toml")
        })
        .unwrap_or_else(|| PathBuf::from("settings.toml"))
}

#[cfg(all(
    not(target_arch = "wasm32"),
    not(target_os = "windows"),
    not(target_os = "macos")
))]
fn config_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|base| base.join("StickerProcess").join("settings.toml"))
        .unwrap_or_else(|| PathBuf::from("settings.toml"))
}

#[cfg(target_arch = "wasm32")]
const LOCAL_STORAGE_KEY: &str = "StickerProcess.settings";

/// 启动时读取设置；缺失/损坏时返回默认值。
#[cfg(not(target_arch = "wasm32"))]
fn load_from(path: &std::path::Path) -> Settings {
    let mut settings = match std::fs::read_to_string(path) {
        Ok(raw) => toml::from_str(&raw).unwrap_or_else(|e| {
            log::warn!("Failed to parse settings.toml, using defaults: {e}");
            Settings::default()
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
        Err(e) => {
            log::warn!("Failed to read settings.toml, using defaults: {e}");
            Settings::default()
        }
    };
    sanitize(&mut settings);
    settings
}

#[cfg(not(target_arch = "wasm32"))]
pub fn load() -> Settings {
    load_from(&config_path())
}

#[cfg(target_arch = "wasm32")]
pub fn load() -> Settings {
    let mut settings = web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(LOCAL_STORAGE_KEY).ok().flatten())
        .and_then(|raw| match serde_json::from_str::<Settings>(&raw) {
            Ok(s) => Some(s),
            Err(e) => {
                log::warn!("Failed to parse localStorage settings, using defaults: {e}");
                None
            }
        })
        .unwrap_or_default();
    sanitize(&mut settings);
    settings
}

/// 公共兜底：输出目录 / 数值项（两平台一致；引擎是类型化枚举，反序列化期
/// 已挡住非法值）。手改的 settings.toml / localStorage 绕过 NumberInput 的
/// UI 钳制：0 KB 上限 → inf 超限比烧满重试；非有限值 → toml 序列化永久失败。
/// 范围与设置面板各 NumberInput 的 min/max 对齐。
fn sanitize(settings: &mut Settings) {
    if settings.output_dir.trim().is_empty() {
        settings.output_dir = default_output_dir();
    }
    let max_kb = settings
        .video_max_size_kb
        .clamp(MIN_MAX_SIZE_KB, MAX_MAX_SIZE_KB);
    if settings.video_max_size_kb != max_kb {
        log::warn!("video_max_size_kb out of range, clamped to {max_kb}");
        settings.video_max_size_kb = max_kb;
    }
    let max_kb = settings
        .image_max_size_kb
        .clamp(MIN_MAX_SIZE_KB, MAX_MAX_SIZE_KB);
    if settings.image_max_size_kb != max_kb {
        log::warn!("image_max_size_kb out of range, clamped to {max_kb}");
        settings.image_max_size_kb = max_kb;
    }
    fn clamp_dim(v: &mut u32, name: &str) {
        let c = clamp_resolution(*v);
        if *v != c {
            log::warn!("{name} out of range ({v}), clamped to {c}");
            *v = c;
        }
    }
    clamp_dim(&mut settings.video_width, "video_width");
    clamp_dim(&mut settings.video_height, "video_height");
    clamp_dim(&mut settings.image_width, "image_width");
    clamp_dim(&mut settings.image_height, "image_height");
    fn clamp_f64(v: &mut f64, min: f64, max: f64, name: &str) {
        let c = if v.is_finite() {
            v.clamp(min, max)
        } else {
            min
        };
        if *v != c {
            log::warn!("{name} out of range ({v}), clamped to {c}");
            *v = c;
        }
    }
    clamp_f64(
        &mut settings.retry_shrink_factor,
        MIN_SHRINK_FACTOR,
        MAX_SHRINK_FACTOR,
        "retry_shrink_factor",
    );
    clamp_f64(&mut settings.target_fps, 0.0, MAX_TARGET_FPS, "target_fps");
    for (i, f) in settings.duration_factors.iter_mut().enumerate() {
        clamp_f64(
            f,
            MIN_SIZE_FACTOR,
            MAX_SIZE_FACTOR,
            &format!("duration_factors[{i}]"),
        );
    }
    let max_retry = settings.max_retry.min(MAX_RETRY_LIMIT);
    if settings.max_retry != max_retry {
        log::warn!(
            "max_retry out of range ({}), clamped to {max_retry}",
            settings.max_retry
        );
        settings.max_retry = max_retry;
    }
    let concurrency = settings.concurrency.clamp(MIN_CONCURRENCY, MAX_CONCURRENCY);
    if settings.concurrency != concurrency {
        log::warn!(
            "concurrency out of range ({}), clamped to {concurrency}",
            settings.concurrency
        );
        settings.concurrency = concurrency;
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn save_to(path: &std::path::Path, settings: &Settings) -> Result<(), String> {
    use std::io::Write;

    // 环境变量缺失回退相对名 "settings.toml" 时 parent() 为 Some("")，必须跳过空父目录。
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let raw = toml::to_string_pretty(settings).map_err(|e| e.to_string())?;
    // 先写临时文件 + sync_all 再改名：fs::write 截断后写或未刷盘遇断电可能留下 0 字节/半截 toml
    // → load 判损坏。tmp 名拼 pid 防并发冲突；失败时清理残留 .tmp 文件。
    let tmp = path.with_extension(format!("toml.{}.tmp", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(raw.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

/// 阻塞写盘（调用方放在 spawn_blocking 中）。
#[cfg(not(target_arch = "wasm32"))]
pub fn save(settings: &Settings) -> Result<(), String> {
    save_to(&config_path(), settings)
}

/// 阻塞写 localStorage（wasm 无独立线程，直接同步写，量级 ~1KB）。
#[cfg(target_arch = "wasm32")]
pub fn save(settings: &Settings) -> Result<(), String> {
    let raw = serde_json::to_string(settings).map_err(|e| e.to_string())?;
    web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .ok_or_else(|| "localStorage unavailable".to_string())?
        .set_item(LOCAL_STORAGE_KEY, &raw)
        .map_err(|e| format!("localStorage set_item failed: {e:?}"))
}

fn default_output_dir() -> String {
    #[cfg(target_os = "windows")]
    if let Some(home) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(home)
            .join("Downloads")
            .join("StickerProcess")
            .to_string_lossy()
            .into();
    }
    #[cfg(all(not(target_arch = "wasm32"), not(target_os = "windows")))]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join("Downloads")
            .join("StickerProcess")
            .to_string_lossy()
            .into();
    }
    let mut output = std::env::current_dir().unwrap_or_else(|e| {
        log::error!("Failed to get current directory: {}", e);
        PathBuf::from(".")
    });
    output.push("output");
    output.to_string_lossy().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(not(target_arch = "wasm32"))] // toml 是桌面专属依赖（wasm 走 serde_json）
    fn roundtrip_default() {
        let raw = toml::to_string_pretty(&Settings::default()).unwrap();
        let parsed: Settings = toml::from_str(&raw).unwrap();
        assert_eq!(parsed, Settings::default());
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))] // toml 是桌面专属依赖（wasm 走 serde_json）
    fn roundtrip_custom() {
        let s = Settings {
            output_dir: r"D:\out put\目录".into(),
            max_retry: 7,
            video_max_size_kb: 128,
            image_max_size_kb: 1024,
            video_width: 1280,
            video_height: 720,
            image_width: 0,
            image_height: 512,
            retry_shrink_factor: 0.9,
            duration_factors: [1.0; 6],
            target_fps: 30.0,
            theme: Theme::Dark,
            language: Language::ZhCn,
            engine: crate::transcoder::Engine::Inprocess,
            keep_input_name: true,
            ..Settings::default()
        };
        let raw = toml::to_string_pretty(&s).unwrap();
        assert_eq!(toml::from_str::<Settings>(&raw).unwrap(), s);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))] // toml 是桌面专属依赖（wasm 走 serde_json）
    fn missing_new_fields_fall_back_to_defaults() {
        // 兼容旧版 settings.toml：缺新字段时用默认值（未知键 gif_factor_multiplier 被忽略）
        let legacy = "output_dir = 'X'\nmax_retry = 2\nvideo_max_size_kb = 256\nimage_max_size_kb = 512\ngif_factor_multiplier = 0.75\ntheme = 'light'\n";
        let parsed: Settings = toml::from_str(legacy).unwrap();
        assert_eq!(parsed.duration_factors, default_duration_factors());
        assert_eq!(parsed.target_fps, 0.0);
        assert_eq!(parsed.retry_shrink_factor, default_retry_shrink_factor());
        // 旧文件缺键时必须仍是"打补丁"（serde bool 默认 false 会静默改行为）
        assert!(parsed.webm_duration_patch);
        // 旧文件缺分辨率键时必须回退默认 512×512（u32 默认 0 会静默变成不缩放）
        assert_eq!(parsed.video_width, 512);
        assert_eq!(parsed.video_height, 512);
        assert_eq!(parsed.image_width, 512);
        assert_eq!(parsed.image_height, 512);
        assert_eq!(parsed.concurrency, 2);
        assert_eq!(parsed.language, Language::System);
        // 缺 engine 键时回退默认 inprocess（零外部依赖）
        assert_eq!(parsed.engine, crate::transcoder::Engine::Inprocess);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))] // toml 是桌面专属依赖（wasm 走 serde_json）
    fn unknown_engine_rejects_the_whole_file() {
        // 类型化后非法值在反序列化期失败，load 落到整体默认——不再是
        // "仅 engine 键回退"。手改非法值本就是罕见路径，load 级兜底已覆盖。
        let raw = "output_dir = 'X'\nengine = 'gpu'\n";
        assert!(toml::from_str::<Settings>(raw).is_err());
    }

    #[test]
    fn sanitize_clamps_out_of_range_values() {
        let mut s = Settings {
            video_max_size_kb: 0,          // inf 超限比的源头
            retry_shrink_factor: f64::NAN, // toml 序列化失败源
            duration_factors: [99.0, 0.0, 1.0, 1.0, 1.0, 1.0],
            target_fps: 1e9,
            video_width: 0,      // 0 合法（保持原尺寸/不限）
            video_height: 5,     // 非零低于 16 → 16
            image_width: 99_999, // 高于 4096 → 4096
            image_height: 100,   // 合法值不变
            ..Settings::default()
        };
        sanitize(&mut s);
        assert_eq!(s.video_max_size_kb, 16);
        assert_eq!(s.retry_shrink_factor, 0.05);
        assert_eq!(s.duration_factors[0], 10.0);
        assert_eq!(s.duration_factors[1], 0.05);
        assert_eq!(s.target_fps, 240.0);
        assert_eq!(s.video_width, 0);
        assert_eq!(s.video_height, MIN_RESOLUTION);
        assert_eq!(s.image_width, MAX_RESOLUTION);
        assert_eq!(s.image_height, 100);
        // 序列化必须恢复可用（toml 桌面专属；wasm 用 serde_json 走 localStorage）
        #[cfg(not(target_arch = "wasm32"))]
        assert!(toml::to_string_pretty(&s).is_ok());

        // 第二轮：上/下限反向与非有限值——四条钳制分支各过一遍
        s.image_max_size_kb = 0;
        s.max_retry = 99;
        s.concurrency = 0;
        s.retry_shrink_factor = 1.5;
        s.target_fps = -10.0;
        s.duration_factors[2] = f64::NAN;
        sanitize(&mut s);
        assert_eq!(s.image_max_size_kb, MIN_MAX_SIZE_KB); // 下限
        assert_eq!(s.max_retry, MAX_RETRY_LIMIT);
        assert_eq!(s.concurrency, MIN_CONCURRENCY);
        s.concurrency = 99;
        sanitize(&mut s);
        assert_eq!(s.concurrency, MAX_CONCURRENCY);
        assert_eq!(s.retry_shrink_factor, MAX_SHRINK_FACTOR); // 上限
        assert_eq!(s.target_fps, 0.0); // 负数钳到 0
        assert_eq!(s.duration_factors[2], MIN_SIZE_FACTOR); // 非有限 → min
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn unknown_theme_deserializes_to_system() {
        let raw = "output_dir = 'X'\nmax_retry = 3\nvideo_max_size_kb = 256\nimage_max_size_kb = 512\ntheme = 'neon'\n";
        let parsed: Settings = toml::from_str(raw).unwrap();
        assert_eq!(parsed.theme, Theme::System);
    }

    #[test]
    fn language_resolve_covers_all_variants() {
        assert_eq!(Language::En.resolve(), "en");
        assert_eq!(Language::ZhCn.resolve(), "zh-CN");
        for lang in Language::ALL {
            assert!(matches!(lang.resolve(), "en" | "zh-CN"));
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn unknown_language_deserializes_to_system() {
        let raw = "output_dir = 'X'\nmax_retry = 3\nvideo_max_size_kb = 256\nimage_max_size_kb = 512\nlanguage = 'xx-YY'\n";
        let parsed: Settings = toml::from_str(raw).unwrap();
        assert_eq!(parsed.language, Language::System);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn output_dir_state_covers_the_four_cases() {
        let base = crate::test_support::TempPath::dir("cfg");
        let base = base.path();
        let mut s = Settings {
            output_dir: base.to_string_lossy().into_owned(),
            ..Settings::default()
        };

        // 已存在的目录
        assert_eq!(s.output_dir_state(), OutputDirState::Ok);
        assert!(s.output_dir_writable(), "temp dir should be writable");
        // 旧固定名是用户文件，不能被写权限探测截断或删除。
        let user_file = base.join(".stickerprocess_write_test");
        std::fs::write(&user_file, b"keep me").unwrap();
        assert!(s.output_dir_writable());
        assert_eq!(std::fs::read(&user_file).unwrap(), b"keep me");

        // 不存在、但父目录在 → 开跑时 create_dir 会成功
        s.output_dir = base.join("child").to_string_lossy().into_owned();
        assert_eq!(s.output_dir_state(), OutputDirState::WillCreate);
        // 还没建出来时不能声称可写（探测不建目录）
        assert!(!s.output_dir_writable());

        // 路径已被一个文件占着 → 建不出来
        let file = base.join("occupied");
        std::fs::write(&file, b"x").unwrap();
        s.output_dir = file.to_string_lossy().into_owned();
        assert_eq!(s.output_dir_state(), OutputDirState::Missing);

        // 父目录本身就不存在
        s.output_dir = base
            .join("nope")
            .join("deeper")
            .to_string_lossy()
            .into_owned();
        assert_eq!(s.output_dir_state(), OutputDirState::Missing);

        // 空串 / 纯空白 = 未设置
        s.output_dir = String::new();
        assert_eq!(s.output_dir_state(), OutputDirState::Missing);
        s.output_dir = "   ".into();
        assert_eq!(s.output_dir_state(), OutputDirState::Missing);

        // 单段相对路径（父目录为 ""）且当前目录不存在同名项 → WillCreate
        let rel = format!("sp_rel_not_exist_{}", std::process::id());
        if !std::path::Path::new(&rel).exists() {
            s.output_dir = rel;
            assert_eq!(s.output_dir_state(), OutputDirState::WillCreate);
        }
    }

    #[test]
    fn default_output_dir_has_expected_suffix() {
        let dir = default_output_dir();
        let has_home = if cfg!(target_os = "windows") {
            std::env::var_os("USERPROFILE").is_some()
        } else if cfg!(target_arch = "wasm32") {
            false
        } else {
            std::env::var_os("HOME").is_some()
        };
        if has_home {
            assert!(dir.ends_with("StickerProcess"), "got {dir}");
        } else {
            assert!(dir.ends_with("output"), "got {dir}");
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn partial_toml_missing_core_fields_preserves_other_settings() {
        let parsed: Settings = toml::from_str("theme = 'dark'\nkeep_input_name = true\n").unwrap();
        assert_eq!(parsed.theme, Theme::Dark);
        assert!(parsed.keep_input_name);
        assert_eq!(parsed.max_retry, 3);
        assert_eq!(
            parsed.video_max_size_kb,
            crate::transcoder::DEFAULT_VIDEO_MAX_SIZE_KB
        );
        assert_eq!(
            parsed.image_max_size_kb,
            crate::transcoder::DEFAULT_IMAGE_MAX_SIZE_KB
        );
    }

    #[test]
    fn sanitize_replaces_whitespace_only_output_dir() {
        let mut s = Settings {
            output_dir: "   \t ".into(),
            ..Settings::default()
        };
        sanitize(&mut s);
        assert_eq!(s.output_dir, default_output_dir());
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn load_from_and_save_to_cover_missing_corrupt_sanitized_and_atomic_roundtrip() {
        let root = crate::test_support::TempPath::dir("cfg_io");
        let cfg_path = root.path().join("nested").join("settings.toml");

        // 1. 缺失文件 → 默认值 + 自动回填默认 output_dir
        let missing = load_from(&cfg_path);
        assert_eq!(missing.output_dir, default_output_dir());
        assert_eq!(
            missing.video_max_size_kb,
            crate::transcoder::DEFAULT_VIDEO_MAX_SIZE_KB
        );

        // 2. 原子写盘（自动创建父目录）→ 回读一致且不残留 .tmp 文件
        let custom = Settings {
            output_dir: root.path().to_string_lossy().into_owned(),
            max_retry: 5,
            video_max_size_kb: 192,
            target_fps: 24.0,
            theme: Theme::Dark,
            language: Language::ZhCn,
            keep_input_name: true,
            ..Settings::default()
        };
        save_to(&cfg_path, &custom).unwrap();
        assert_eq!(load_from(&cfg_path), custom);
        let leftovers: Vec<_> = std::fs::read_dir(cfg_path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers, vec!["settings.toml"]);

        // 3. 损坏 TOML / 非法 engine → 回退默认并回填 output_dir
        std::fs::write(&cfg_path, "not valid = [toml").unwrap();
        let corrupt = load_from(&cfg_path);
        assert_eq!(corrupt.output_dir, default_output_dir());
        assert_eq!(corrupt.max_retry, Settings::default().max_retry);

        std::fs::write(&cfg_path, "output_dir = 'X'\nengine = 'gpu'\n").unwrap();
        let bad_engine = load_from(&cfg_path);
        assert_eq!(bad_engine.engine, crate::transcoder::Engine::Inprocess);
        assert_eq!(bad_engine.output_dir, default_output_dir());

        // 4. 越界手改值 → load_from 保留合法字段并经 sanitize 钳制越界项
        let out_of_range = Settings {
            output_dir: "X".into(),
            video_max_size_kb: 0,
            max_retry: 99,
            concurrency: 0,
            ..Settings::default()
        };
        save_to(&cfg_path, &out_of_range).unwrap();
        let clamped = load_from(&cfg_path);
        assert_eq!(clamped.output_dir, "X");
        assert_eq!(clamped.video_max_size_kb, MIN_MAX_SIZE_KB);
        assert_eq!(clamped.max_retry, MAX_RETRY_LIMIT);
        assert_eq!(clamped.concurrency, MIN_CONCURRENCY);
    }

    #[test]
    fn format_resolution_covers_all_modes() {
        assert_eq!(format_resolution(512, 512, "en"), "512\u{00d7}512");
        assert_eq!(format_resolution(1280, 0, "en"), "1280\u{00d7}auto");
        assert_eq!(format_resolution(0, 720, "en"), "auto\u{00d7}720");
        assert_eq!(format_resolution(0, 0, "en"), "original");
        assert_eq!(format_resolution(1280, 0, "zh-CN"), "1280\u{00d7}自动");
        assert_eq!(format_resolution(0, 0, "zh-CN"), "原始尺寸");
    }

    #[test]
    fn presets_apply_and_preserve_user_environment() {
        let mut s = Settings {
            output_dir: "/tmp/custom".into(),
            theme: Theme::Dark,
            engine: crate::transcoder::Engine::Sidecar,
            keep_input_name: true,
            ..Settings::default()
        };
        let emoji = &PRESETS[1];
        s.apply_preset(emoji);
        assert!(s.matches_preset(emoji));
        assert!(!s.matches_preset(&PRESETS[0]));
        assert_eq!(s.video_width, 100);
        assert_eq!(s.image_height, 100);
        assert_eq!(s.target_fps, 30.0);
        // 保留环境类字段
        assert_eq!(s.output_dir, "/tmp/custom");
        assert_eq!(s.theme, Theme::Dark);
        assert_eq!(s.engine, crate::transcoder::Engine::Sidecar);
        assert!(s.keep_input_name);

        let icon = &PRESETS[2];
        s.apply_preset(icon);
        assert!(s.matches_preset(icon));
        assert_eq!(s.video_max_size_kb, 32);
    }
}
