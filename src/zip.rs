//! 极简纯 Rust Store 模式（无压缩）ZIP 归档构造器（网页端 Download All 用）。
//!
//! 贴纸产物已是高度压缩的 VP9 webm / oxipng png，再走 Deflate 几乎零收益却会引入
//! 压缩库体积与 CPU 开销；Store 模式（method = 0）零外部依赖即可秒级打包全部产物，
//! 并写入 UTF-8 标志位（bit 11 = `0x0800`）与标准 IEEE CRC-32。

use std::collections::HashSet;

const LOCAL_FILE_HEADER_SIG: u32 = 0x0403_4b50;
const CENTRAL_DIR_HEADER_SIG: u32 = 0x0201_4b50;
const EOCD_SIG: u32 = 0x0605_4b50;
const VERSION_NEEDED: u16 = 20;
const VERSION_MADE_BY: u16 = (3 << 8) | 20; // Unix + 2.0
const UNIX_FILE_EXTERNAL_ATTRS: u32 = 0o100_644u32 << 16; // S_IFREG | 0644
const FLAG_UTF8: u16 = 0x0800;
const METHOD_STORE: u16 = 0;
const DOS_TIME_ZERO: u16 = 0x0000;
const DOS_DATE_EPOCH: u16 = 0x0021; // 1980-01-01

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// 计算 IEEE 802.3 CRC-32。
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    !crc
}

struct EntryMeta {
    name: Vec<u8>,
    crc: u32,
    size: u32,
    offset: u32,
}

/// 单次构建 Store-mode ZIP 的增量写入器。
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[derive(Default)]
pub struct ZipBuilder {
    buf: Vec<u8>,
    entries: Vec<EntryMeta>,
    used_names: HashSet<String>,
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
impl ZipBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 清洗文件名（去掉路径分隔符、Windows 非法字符与控制字符）并大小写无关挑选唯一名
    /// （`a (2).webm`）；不修改 `used_names`，由调用方在全部校验通过后再登记。
    fn pick_unique_name(&self, raw: &str) -> String {
        let cleaned: String = raw
            .trim_start_matches(['/', '\\'])
            .chars()
            .map(|c| match c {
                '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                c if c.is_control() => '_',
                c => c,
            })
            .collect();
        let base = if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
            "sticker".to_string()
        } else {
            cleaned
        };

        if !self.used_names.contains(&base.to_ascii_lowercase()) {
            return base;
        }
        let (stem, ext) = match base.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s, Some(e)),
            _ => (base.as_str(), None),
        };
        let mut n = 2usize;
        loop {
            let candidate = match ext {
                Some(e) => format!("{stem} ({n}).{e}"),
                None => format!("{stem} ({n})"),
            };
            if !self.used_names.contains(&candidate.to_ascii_lowercase()) {
                return candidate;
            }
            n += 1;
        }
    }

    pub fn add_file(&mut self, raw_name: &str, data: &[u8]) -> Result<(), &'static str> {
        if self.entries.len() >= u16::MAX as usize {
            return Err("too many files for standard zip");
        }
        let size = u32::try_from(data.len()).map_err(|_| "file exceeds 4 GiB zip limit")?;
        let offset =
            u32::try_from(self.buf.len()).map_err(|_| "zip archive exceeds 4 GiB limit")?;

        let name = self.pick_unique_name(raw_name);
        let name_bytes = name.as_bytes();
        let name_len =
            u16::try_from(name_bytes.len()).map_err(|_| "filename exceeds 64 KiB zip limit")?;
        let crc = crc32(data);

        let entry_end = self
            .buf
            .len()
            .checked_add(30 + name_bytes.len())
            .and_then(|n| n.checked_add(data.len()))
            .ok_or("zip size overflow")?;
        u32::try_from(entry_end).map_err(|_| "zip archive exceeds 4 GiB limit")?;

        self.used_names.insert(name.to_ascii_lowercase());

        self.buf
            .extend_from_slice(&LOCAL_FILE_HEADER_SIG.to_le_bytes());
        self.buf.extend_from_slice(&VERSION_NEEDED.to_le_bytes());
        self.buf.extend_from_slice(&FLAG_UTF8.to_le_bytes());
        self.buf.extend_from_slice(&METHOD_STORE.to_le_bytes());
        self.buf.extend_from_slice(&DOS_TIME_ZERO.to_le_bytes());
        self.buf.extend_from_slice(&DOS_DATE_EPOCH.to_le_bytes());
        self.buf.extend_from_slice(&crc.to_le_bytes());
        self.buf.extend_from_slice(&size.to_le_bytes());
        self.buf.extend_from_slice(&size.to_le_bytes());
        self.buf.extend_from_slice(&name_len.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra field len
        self.buf.extend_from_slice(name_bytes);
        self.buf.extend_from_slice(data);

        self.entries.push(EntryMeta {
            name: name_bytes.to_vec(),
            crc,
            size,
            offset,
        });
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<u8>, &'static str> {
        let cd_offset =
            u32::try_from(self.buf.len()).map_err(|_| "zip central directory offset overflow")?;
        for entry in &self.entries {
            let name_len = entry.name.len() as u16;
            self.buf
                .extend_from_slice(&CENTRAL_DIR_HEADER_SIG.to_le_bytes());
            self.buf.extend_from_slice(&VERSION_MADE_BY.to_le_bytes());
            self.buf.extend_from_slice(&VERSION_NEEDED.to_le_bytes());
            self.buf.extend_from_slice(&FLAG_UTF8.to_le_bytes());
            self.buf.extend_from_slice(&METHOD_STORE.to_le_bytes());
            self.buf.extend_from_slice(&DOS_TIME_ZERO.to_le_bytes());
            self.buf.extend_from_slice(&DOS_DATE_EPOCH.to_le_bytes());
            self.buf.extend_from_slice(&entry.crc.to_le_bytes());
            self.buf.extend_from_slice(&entry.size.to_le_bytes());
            self.buf.extend_from_slice(&entry.size.to_le_bytes());
            self.buf.extend_from_slice(&name_len.to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment len
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk number start
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            self.buf
                .extend_from_slice(&UNIX_FILE_EXTERNAL_ATTRS.to_le_bytes()); // external attrs (Unix 0644)
            self.buf.extend_from_slice(&entry.offset.to_le_bytes());
            self.buf.extend_from_slice(&entry.name);
        }
        let cd_size = u32::try_from(self.buf.len() - cd_offset as usize)
            .map_err(|_| "zip central directory size overflow")?;
        let count = u16::try_from(self.entries.len()).map_err(|_| "zip entry count overflow")?;

        self.buf.extend_from_slice(&EOCD_SIG.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk number
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
        self.buf.extend_from_slice(&count.to_le_bytes());
        self.buf.extend_from_slice(&count.to_le_bytes());
        self.buf.extend_from_slice(&cd_size.to_le_bytes());
        self.buf.extend_from_slice(&cd_offset.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment len
        Ok(self.buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16_le(b: &[u8], off: usize) -> u16 {
        u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
    }

    fn u32_le(b: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
    }

    /// 按 ZIP 规范从 EOCD -> Central Directory -> Local Header 完整解包校验。
    fn parse_zip_entries(archive: &[u8]) -> Vec<(String, Vec<u8>)> {
        let eocd = archive.len() - 22;
        assert_eq!(u32_le(archive, eocd), EOCD_SIG);
        let count = u16_le(archive, eocd + 8) as usize;
        assert_eq!(u16_le(archive, eocd + 10) as usize, count);
        let cd_size = u32_le(archive, eocd + 12) as usize;
        let cd_offset = u32_le(archive, eocd + 16) as usize;
        assert_eq!(cd_offset + cd_size, eocd);

        let mut out = Vec::with_capacity(count);
        let mut cursor = cd_offset;
        for _ in 0..count {
            assert_eq!(u32_le(archive, cursor), CENTRAL_DIR_HEADER_SIG);
            assert_eq!(u16_le(archive, cursor + 8), FLAG_UTF8);
            assert_eq!(u16_le(archive, cursor + 10), METHOD_STORE);
            let cd_crc = u32_le(archive, cursor + 16);
            let cd_comp = u32_le(archive, cursor + 20) as usize;
            let cd_uncomp = u32_le(archive, cursor + 24) as usize;
            assert_eq!(cd_comp, cd_uncomp);
            let name_len = u16_le(archive, cursor + 28) as usize;
            assert_eq!(u32_le(archive, cursor + 38), UNIX_FILE_EXTERNAL_ATTRS);
            let local_off = u32_le(archive, cursor + 42) as usize;
            let cd_name =
                std::str::from_utf8(&archive[cursor + 46..cursor + 46 + name_len]).unwrap();

            assert_eq!(u32_le(archive, local_off), LOCAL_FILE_HEADER_SIG);
            assert_eq!(u16_le(archive, local_off + 6), FLAG_UTF8);
            assert_eq!(u16_le(archive, local_off + 8), METHOD_STORE);
            assert_eq!(u32_le(archive, local_off + 14), cd_crc);
            let lf_name_len = u16_le(archive, local_off + 26) as usize;
            assert_eq!(lf_name_len, name_len);
            let data_start = local_off + 30 + lf_name_len;
            let payload = archive[data_start..data_start + cd_uncomp].to_vec();
            assert_eq!(crc32(&payload), cd_crc);
            out.push((cd_name.to_string(), payload));
            cursor += 46 + name_len;
        }
        assert_eq!(cursor, eocd);
        out
    }

    #[test]
    fn crc32_matches_standard_vector() {
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn zip_roundtrip_multiple_and_utf8_files() {
        let mut z = ZipBuilder::new();
        assert!(z.is_empty());
        z.add_file("hello.png", b"\x89PNG\r\n\x1a\nhello").unwrap();
        z.add_file("贴纸.webm", b"\x1a\x45\xdf\xa3vp9").unwrap();
        z.add_file("empty.png", b"").unwrap();
        assert!(!z.is_empty());

        let archive = z.finish().unwrap();
        let entries = parse_zip_entries(&archive);
        assert_eq!(
            entries,
            vec![
                ("hello.png".into(), b"\x89PNG\r\n\x1a\nhello".to_vec()),
                ("贴纸.webm".into(), b"\x1a\x45\xdf\xa3vp9".to_vec()),
                ("empty.png".into(), Vec::new()),
            ]
        );
    }

    #[test]
    fn zip_deduplicates_and_sanitizes_names() {
        let mut z = ZipBuilder::new();
        z.add_file("a.png", b"1").unwrap();
        z.add_file("a.png", b"2").unwrap();
        z.add_file("A.PNG", b"3").unwrap();
        z.add_file("/../dir/b.webm", b"4").unwrap();
        z.add_file("...", b"5").unwrap();

        let archive = z.finish().unwrap();
        let names: Vec<String> = parse_zip_entries(&archive)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(
            names,
            ["a.png", "a (2).png", "A (3).PNG", ".._dir_b.webm", "..."]
        );
        assert!(names.iter().all(|n| !n.contains('/') && !n.contains('\\')));
    }

    #[test]
    fn zip_handles_empty_archive_special_names_control_chars_and_extensionless_dups() {
        let empty = ZipBuilder::new().finish().unwrap();
        assert_eq!(empty.len(), 22);
        assert!(parse_zip_entries(&empty).is_empty());

        let mut z = ZipBuilder::new();
        z.add_file("", b"1").unwrap();
        z.add_file(".", b"2").unwrap();
        z.add_file("..", b"3").unwrap();
        z.add_file("a\nb\tc\0.png", b"4").unwrap();
        z.add_file("README", b"5").unwrap();
        z.add_file("readme", b"6").unwrap();

        let archive = z.finish().unwrap();
        let names: Vec<String> = parse_zip_entries(&archive)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(
            names,
            [
                "sticker",
                "sticker (2)",
                "sticker (3)",
                "a_b_c_.png",
                "README",
                "readme (2)",
            ]
        );
    }

    #[test]
    fn zip_sanitizes_windows_illegal_chars_and_keeps_used_names_clean_on_error() {
        let mut z = ZipBuilder::new();
        z.add_file(r#"a:b*c?d"e<f>g|h.png"#, b"1").unwrap();
        let huge_name = "x".repeat(u16::MAX as usize + 1);
        assert!(z.add_file(&huge_name, b"2").is_err());
        assert!(!z.used_names.contains(&huge_name));

        let archive = z.finish().unwrap();
        let entries = parse_zip_entries(&archive);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "a_b_c_d_e_f_g_h.png");
    }
}
