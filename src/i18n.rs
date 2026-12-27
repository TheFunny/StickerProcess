//! 国际化基础设施（基于 `rust-i18n` 编译期嵌入 `locales/*.toml`）。
//!
//! 设计约定：
//! - **不依赖全局 `rust_i18n::set_locale()`**：显式传 `locale = ...`，避免并行测试互踩
//!   全局状态，并让 Dioxus 组件通过 [`use_locale`] 订阅 `Settings.language` 变化自动重渲染。
//! - 桌面端通过 `sys-locale` 读取系统语言；Web 端直接读取 `window.navigator.language`。

use dioxus::prelude::*;
use std::sync::OnceLock;

/// 将 BCP-47 / POSIX 语言标签匹配为已内置的 locale（未内置返回 `None`）。
fn match_supported_locale(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase().replace('_', "-");
    if lower == "zh"
        || lower.starts_with("zh-cn")
        || lower.starts_with("zh-hans")
        || lower.starts_with("zh-sg")
    {
        Some("zh-CN")
    } else if lower == "en" || lower.starts_with("en-") {
        Some("en")
    } else {
        None
    }
}

/// 将 BCP-47 / POSIX 语言标签归一化到已内置的 locale 代码，未知语言回落 `"en"`。
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub fn normalize_locale(raw: &str) -> &'static str {
    match_supported_locale(raw).unwrap_or("en")
}

/// 按系统首选语言顺序挑选首个已内置的 locale：
/// - `["en-US", "zh-Hans-CN"]` 尊重首选英文 → `"en"`；
/// - `["ja-JP", "zh-Hans-CN"]` 跳过未内置的日语命中次选中文 → `"zh-CN"`；
/// - 全未命中回落 `"en"`。
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn pick_preferred_locale<I, S>(locales: I) -> &'static str
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    locales
        .into_iter()
        .find_map(|l| match_supported_locale(l.as_ref()))
        .unwrap_or("en")
}

/// 探测系统/浏览器默认语言（进程内缓存一次）。
pub fn detect_system_locale() -> &'static str {
    static DETECTED: OnceLock<&'static str> = OnceLock::new();
    DETECTED.get_or_init(|| {
        #[cfg(not(target_arch = "wasm32"))]
        {
            pick_preferred_locale(sys_locale::get_locales())
        }
        #[cfg(target_arch = "wasm32")]
        {
            web_sys::window()
                .and_then(|w| w.navigator().language())
                .map(|l| normalize_locale(&l))
                .unwrap_or("en")
        }
    })
}

/// 组件内订阅当前生效的 locale 代码（仅 `Settings.language` 变更时触发下游重渲染）。
pub fn use_locale() -> Memo<&'static str> {
    let ctx = use_context::<crate::app::UiState>();
    use_memo(move || ctx.settings.read().language.resolve())
}

/// 显式传 `locale` 的翻译宏，转发到 `rust_i18n::t!`。
macro_rules! tr {
    ($locale:expr, $key:expr $(, $($args:tt)*)?) => {
        rust_i18n::t!($key, locale = $locale $(, $($args)*)?)
    };
}

pub(crate) use tr;

#[cfg(test)]
mod tests {
    use super::{normalize_locale, pick_preferred_locale};

    #[test]
    fn normalize_locale_maps_variants_and_falls_back() {
        assert_eq!(normalize_locale("zh"), "zh-CN");
        assert_eq!(normalize_locale("zh-CN"), "zh-CN");
        assert_eq!(normalize_locale("zh_CN.UTF-8"), "zh-CN");
        assert_eq!(normalize_locale("zh-Hans-CN"), "zh-CN");
        assert_eq!(normalize_locale("zh-SG"), "zh-CN");
        assert_eq!(normalize_locale("en-US"), "en");
        assert_eq!(normalize_locale("ja-JP"), "en");
        assert_eq!(normalize_locale(""), "en");
    }

    #[test]
    fn pick_preferred_locale_respects_primary_english_and_secondary_supported() {
        assert_eq!(pick_preferred_locale(["en-US", "zh-Hans-CN"]), "en");
        assert_eq!(pick_preferred_locale(["zh-Hans-CN", "en-US"]), "zh-CN");
        assert_eq!(pick_preferred_locale(["ja-JP", "zh-CN"]), "zh-CN");
        assert_eq!(pick_preferred_locale(["ja-JP", "fr-FR"]), "en");
        assert_eq!(pick_preferred_locale::<[&str; 0], &str>([]), "en");
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod locale_guards {
        use std::collections::{BTreeMap, BTreeSet};
        use std::fs;
        use std::path::{Path, PathBuf};

        const FALLBACK_LOCALE: &str = "en";

        fn locales_dir() -> PathBuf {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("locales")
        }

        fn flatten_toml(prefix: &str, value: &toml::Value, out: &mut BTreeMap<String, String>) {
            match value {
                toml::Value::Table(map) => {
                    for (k, v) in map {
                        let full = if prefix.is_empty() {
                            k.clone()
                        } else {
                            format!("{prefix}.{k}")
                        };
                        flatten_toml(&full, v, out);
                    }
                }
                toml::Value::String(s) => {
                    assert!(
                        !s.trim().is_empty(),
                        "empty translation value for key '{prefix}'"
                    );
                    out.insert(prefix.to_string(), s.clone());
                }
                other => panic!("unexpected non-string TOML value at '{prefix}': {other:?}"),
            }
        }

        fn load_locale_map(path: &Path) -> BTreeMap<String, String> {
            let raw = fs::read_to_string(path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let parsed: toml::Value = toml::from_str(&raw)
                .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));
            let mut map = BTreeMap::new();
            flatten_toml("", &parsed, &mut map);
            map
        }

        fn extract_placeholders(text: &str) -> BTreeSet<String> {
            let mut set = BTreeSet::new();
            let bytes = text.as_bytes();
            let mut i = 0;
            while i + 1 < bytes.len() {
                if bytes[i] == b'%' && bytes[i + 1] == b'{' {
                    let start = i + 2;
                    let end = text[start..]
                        .find('}')
                        .map(|off| start + off)
                        .unwrap_or_else(|| panic!("unclosed placeholder in '{text}'"));
                    let name = &text[start..end];
                    assert!(!name.is_empty(), "empty placeholder in '{text}'");
                    set.insert(name.to_string());
                    i = end + 1;
                } else {
                    i += 1;
                }
            }
            set
        }

        fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect_rs_files(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }

        /// 提取源码中 `tr!(<locale>, "<key>" ...)` 的所有字面量 key（忽略 `//` 注释行）。
        fn extract_tr_keys(src: &str) -> Vec<String> {
            // 先跳过纯注释行，避免文档注释示例触发误报（不影响含 `https://` 的字符串字面量）
            let stripped: String = src
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            let src = stripped.as_str();
            let mut keys = Vec::new();
            let bytes = src.as_bytes();
            let needle = b"tr!(";
            let mut i = 0;
            while i + needle.len() <= bytes.len() {
                if &bytes[i..i + needle.len()] == needle {
                    // 确保不是 `str!(` 或标识符后缀（如 `foo_tr!(`）
                    let prev_ok = i == 0 || {
                        let c = bytes[i - 1];
                        !(c.is_ascii_alphanumeric() || c == b'_')
                    };
                    if prev_ok {
                        // 跳过第一个参数（到顶层逗号为止）
                        let mut j = i + needle.len();
                        let mut depth = 0usize;
                        let mut found_comma = false;
                        while j < bytes.len() {
                            match bytes[j] {
                                b'(' | b'[' | b'{' => depth += 1,
                                b')' | b']' | b'}' => {
                                    if depth == 0 {
                                        break;
                                    }
                                    depth -= 1;
                                }
                                b',' if depth == 0 => {
                                    j += 1;
                                    found_comma = true;
                                    break;
                                }
                                _ => {}
                            }
                            j += 1;
                        }
                        if found_comma {
                            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                                j += 1;
                            }
                            if j < bytes.len() && bytes[j] == b'"' {
                                j += 1;
                                let start = j;
                                while j < bytes.len() && bytes[j] != b'"' {
                                    if bytes[j] == b'\\' {
                                        j += 2;
                                    } else {
                                        j += 1;
                                    }
                                }
                                if j < bytes.len() {
                                    keys.push(src[start..j].to_string());
                                }
                            }
                        }
                    }
                    i += needle.len();
                } else {
                    i += 1;
                }
            }
            keys
        }

        #[test]
        fn locale_files_have_identical_keys() {
            let dir = locales_dir();
            let fallback_path = dir.join(format!("{FALLBACK_LOCALE}.toml"));
            let fallback = load_locale_map(&fallback_path);
            let fallback_keys: BTreeSet<&String> = fallback.keys().collect();
            assert!(!fallback_keys.is_empty(), "fallback locale cannot be empty");

            let mut checked_locales = BTreeSet::new();
            checked_locales.insert(FALLBACK_LOCALE.to_string());

            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                    continue;
                }
                let stem = path.file_stem().unwrap().to_str().unwrap().to_string();
                checked_locales.insert(stem.clone());
                if stem == FALLBACK_LOCALE {
                    continue;
                }
                let other = load_locale_map(&path);
                let other_keys: BTreeSet<&String> = other.keys().collect();

                let missing: Vec<_> = fallback_keys.difference(&other_keys).collect();
                let extra: Vec<_> = other_keys.difference(&fallback_keys).collect();
                assert!(
                    missing.is_empty() && extra.is_empty(),
                    "locale '{stem}' keys mismatch against '{FALLBACK_LOCALE}': missing={missing:?}, extra={extra:?}"
                );
            }

            // 确认 Language 枚举列出的每个显式语言都有对应文件
            for lang in crate::config::Language::ALL {
                let code = lang.resolve();
                assert!(
                    checked_locales.contains(code),
                    "Language::{lang:?} resolved to '{code}', but locales/{code}.toml does not exist"
                );
            }
        }

        #[test]
        fn locale_placeholders_match_fallback() {
            let dir = locales_dir();
            let fallback = load_locale_map(&dir.join(format!("{FALLBACK_LOCALE}.toml")));

            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                    continue;
                }
                let stem = path.file_stem().unwrap().to_str().unwrap();
                if stem == FALLBACK_LOCALE {
                    continue;
                }
                let other = load_locale_map(&path);
                for (key, en_val) in &fallback {
                    if let Some(other_val) = other.get(key) {
                        let en_ph = extract_placeholders(en_val);
                        let other_ph = extract_placeholders(other_val);
                        assert_eq!(
                            en_ph, other_ph,
                            "placeholder mismatch for key '{key}' in locale '{stem}': en={en_ph:?}, {stem}={other_ph:?}"
                        );
                    }
                }
            }
        }

        #[test]
        fn source_tr_keys_match_en_without_missing_or_orphans() {
            let fallback = load_locale_map(&locales_dir().join(format!("{FALLBACK_LOCALE}.toml")));
            let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
            let mut files = Vec::new();
            collect_rs_files(&src_dir, &mut files);

            let mut missing = Vec::new();
            let mut referenced = BTreeSet::new();
            for file in files {
                let content = fs::read_to_string(&file).unwrap();
                for key in extract_tr_keys(&content) {
                    referenced.insert(key.clone());
                    if !fallback.contains_key(&key) {
                        missing.push(format!("{}: {key}", file.display()));
                    }
                }
            }
            assert!(
                !referenced.is_empty(),
                "expected at least one tr!() call in src/"
            );
            assert!(
                missing.is_empty(),
                "tr!() referenced keys missing from locales/{FALLBACK_LOCALE}.toml:\n{}",
                missing.join("\n")
            );
            let orphans: Vec<_> = fallback
                .keys()
                .filter(|k| !referenced.contains(*k))
                .collect();
            assert!(
                orphans.is_empty(),
                "unused keys in locales/{FALLBACK_LOCALE}.toml not referenced by any tr!(): {orphans:?}"
            );
        }
    }
}
