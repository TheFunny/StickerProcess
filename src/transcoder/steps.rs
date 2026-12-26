//! 转码的两个收尾步骤：webm 时长补丁与图片管道（oxipng）。

use super::{TranscodeError, Transcoder};
#[cfg(feature = "desktop")]
use ffmpeg_sidecar::child::FfmpegChild;
#[cfg(feature = "desktop")]
use std::io::BufReader;
#[cfg(feature = "desktop")]
use std::io::Read;
#[cfg(feature = "desktop")]
use std::sync::atomic::Ordering;

impl Transcoder {
    /// webm 时长补丁（桌面 Path 源）：只读头部定位 Duration，原地覆写 8 字节
    /// （载荷值语义见 `patch_webm_bytes`）。
    /// 旧实现读全文件 + 整写一遍——每次尝试为改 8 字节多一轮全量 I/O。
    /// 设置关掉补丁时直接返回（产物保留编码器给的原始 Duration）。
    #[cfg(feature = "desktop")]
    pub(super) fn run_video(&mut self) -> Result<(), TranscodeError> {
        if !self.options.duration_patch {
            return Ok(());
        }
        let path = self
            .get_output()
            .ok_or(TranscodeError::OutputNotSet)?
            .clone();
        patch_webm_file(&path)
    }
}

/// Duration 位于首个 Cluster 之前；限制扫描窗口即可避免高配置产物按全文分配。
#[cfg(feature = "desktop")]
const MAX_HEADER_SCAN: usize = 8 * 1024 * 1024;

/// 磁盘补丁：单次读写句柄只读最多 8 MiB 定位头部，再原地 seek 写 Duration 载荷（4/8 字节）。
/// 不能用 `fs::write`：它先截断再写，中途失败会毁掉已编码完成的好文件。
#[cfg(feature = "desktop")]
fn patch_webm_file(path: &std::path::Path) -> Result<(), TranscodeError> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|_| TranscodeError::DurationPatch("failed to open output file"))?;
    let total = file
        .metadata()
        .map_err(|_| TranscodeError::DurationPatch("failed to stat output file"))?
        .len();
    let scan_len = total.min(MAX_HEADER_SCAN as u64) as usize;
    let mut data = vec![0u8; scan_len];
    file.read_exact(&mut data)
        .map_err(|_| TranscodeError::DurationPatch("failed to read output header"))?;
    let field = find_duration_payload(&data)?;
    let bytes_4;
    let bytes_8;
    let payload: &[u8] = if field.len == 4 {
        bytes_4 = 100f32.to_be_bytes();
        &bytes_4
    } else {
        bytes_8 = 100f64.to_be_bytes();
        &bytes_8
    };
    file.seek(SeekFrom::Start(field.offset as u64))
        .and_then(|_| file.write_all(payload))
        .map_err(|_| TranscodeError::DurationPatch("error writing file"))
}

const EBML_SEGMENT_ID: u32 = 0x1853_8067;
const EBML_INFO_ID: u32 = 0x1549_A966;
const EBML_CLUSTER_ID: u32 = 0x1F43_B675;
const EBML_DURATION_ID: u32 = 0x4489;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DurationField {
    offset: usize,
    len: usize,
}

/// 读取 1..=4 字节 EBML Element ID（保留 VINT marker bit）。
fn read_ebml_id(data: &[u8], pos: usize) -> Option<(u32, usize)> {
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 4 || pos.checked_add(width)? > data.len() {
        return None;
    }
    let mut id = 0u32;
    for &b in &data[pos..pos + width] {
        id = (id << 8) | u32::from(b);
    }
    Some((id, pos + width))
}

/// 读取 1..=8 字节 EBML VINT 数据长度（去掉 marker bit）；全 1 表示未知长度（`None`）。
fn read_ebml_size(data: &[u8], pos: usize) -> Option<(Option<u64>, usize)> {
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 8 || pos.checked_add(width)? > data.len() {
        return None;
    }
    let mask = 1u8 << (8 - width);
    let mut val = u64::from(first & !mask);
    let mut all_ones = (first & !mask) == (mask - 1);
    for &b in &data[pos + 1..pos + width] {
        val = (val << 8) | u64::from(b);
        if b != 0xFF {
            all_ones = false;
        }
    }
    let size = if all_ones { None } else { Some(val) };
    Some((size, pos + width))
}

struct EbmlElement {
    id: u32,
    payload: usize,
    size: Option<u64>,
    end: usize,
}

struct EbmlIter<'a> {
    data: &'a [u8],
    pos: usize,
    limit: usize,
}

impl<'a> EbmlIter<'a> {
    fn new(data: &'a [u8], start: usize, limit: usize) -> Self {
        Self {
            data,
            pos: start,
            limit: limit.min(data.len()),
        }
    }
}

impl Iterator for EbmlIter<'_> {
    type Item = EbmlElement;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.limit {
            return None;
        }
        let slice = &self.data[..self.limit];
        let (id, after_id) = read_ebml_id(slice, self.pos)?;
        let (size, payload) = read_ebml_size(slice, after_id)?;
        let end = match size {
            Some(n) => payload
                .saturating_add(usize::try_from(n).unwrap_or(usize::MAX))
                .min(self.limit),
            None => self.limit,
        };
        let prev = self.pos;
        self.pos = if size.is_none() || end <= prev {
            self.limit
        } else {
            end
        };
        Some(EbmlElement {
            id,
            payload,
            size,
            end,
        })
    }
}

/// 按 EBML 结构遍历 `Segment` → `Info` → `Duration`（支持 4/8 字节浮点）。
///
/// 相比裸字节滑窗扫描：
/// - `SeekHead` 的 `SeekID` 若包含 Cluster ID（`1F 43 B6 75`）并排在 `Info` 之前，
///   结构化跳过 SeekHead 不会提前截断扫描；
/// - 非 `Info` 元素（`SeekHead`/`Void`/`Cluster`）里的伪造 `44 89 88` 不会被误改。
fn find_duration_payload(data: &[u8]) -> Result<DurationField, TranscodeError> {
    let Some(segment) = EbmlIter::new(data, 0, data.len()).find(|el| el.id == EBML_SEGMENT_ID)
    else {
        return Err(TranscodeError::DurationPatch("duration element not found"));
    };

    for child in EbmlIter::new(data, segment.payload, segment.end) {
        if child.id == EBML_CLUSTER_ID || child.size.is_none() {
            break;
        }
        if child.id != EBML_INFO_ID {
            continue;
        }
        for info_el in EbmlIter::new(data, child.payload, child.end) {
            let Some(i_len) = info_el.size else {
                break;
            };
            if info_el.id != EBML_DURATION_ID {
                continue;
            }
            if i_len != 4 && i_len != 8 {
                return Err(TranscodeError::DurationPatch(
                    "unsupported duration element size",
                ));
            }
            let len = i_len as usize;
            if info_el
                .payload
                .checked_add(len)
                .is_some_and(|e| e <= child.end)
            {
                return Ok(DurationField {
                    offset: info_el.payload,
                    len,
                });
            }
            return Err(TranscodeError::DurationPatch("duration payload truncated"));
        }
    }
    Err(TranscodeError::DurationPatch("duration element not found"))
}

/// 内存字节补丁（网页端 Bytes 源）。
///
/// 载荷写成 100 **Segment Ticks**：TimestampScale 恒为 1e6 ns（1 tick = 1 ms），
/// 即对外声称 0.1 s，让产物绕过 Telegram 的贴纸时长检测（超长文件会被拒收）。
/// 桌面生产路径是 patch_webm_file（原地 4/8 字节写），本函数只被 wasm 的
/// finish_web_job 与回归测试消费。
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(super) fn patch_webm_bytes(mut data: Vec<u8>) -> Result<Vec<u8>, TranscodeError> {
    let field = find_duration_payload(&data)?;
    if field.len == 4 {
        data[field.offset..field.offset + 4].copy_from_slice(&100f32.to_be_bytes());
    } else {
        data[field.offset..field.offset + 8].copy_from_slice(&100f64.to_be_bytes());
    }
    Ok(data)
}

#[cfg(feature = "desktop")]
impl Transcoder {
    /// 图片管道（sidecar）：ffmpeg stdout PNG → 共享 oxipng 管道写盘。
    /// oxipng 优化逻辑在 inprocess.rs::write_optimized_png（两引擎共用）。
    pub(super) fn run_image(&mut self, process: &mut FfmpegChild) -> Result<(), TranscodeError> {
        use std::sync::mpsc::RecvTimeoutError;

        const POLL: std::time::Duration = std::time::Duration::from_millis(100);
        /// 防止异常编码输出无限撑爆内存（64 MiB 足够容纳 4096×4096 RGBA PNG）。
        const MAX_IMAGE_STDOUT_BYTES: usize = 64 * 1024 * 1024;

        let std_out = process
            .take_stdout()
            .ok_or(TranscodeError::ImagePipe("stdout not piped"))?;
        // 必须在读 stdout 之前并发排干 stderr：Windows 管道缓冲仅 4 KiB，
        // 大 EXIF/ICC 元数据或解码告警写满 stderr 会让 ffmpeg 阻塞在写端，
        // 与等 stdout EOF 的主线程形成死锁。
        let stderr_handle = process.take_stderr().map(|mut stderr| {
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut stderr, &mut std::io::sink());
            })
        });
        // stdout 读到 EOF 可能要等 ffmpeg 退出：放独立线程读，主线程按拍轮询
        // cancel_flag（否则卡住的解码让 Cancel 同样失效）。
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let stdout_handle = std::thread::spawn(move || {
            let mut reader = BufReader::new(std_out).take((MAX_IMAGE_STDOUT_BYTES + 1) as u64);
            let mut buffer = Vec::new();
            let ok = reader.read_to_end(&mut buffer).is_ok();
            tx.send((buffer, ok)).ok();
        });
        let join_pipes = |stdout_h: std::thread::JoinHandle<()>,
                          stderr_h: Option<std::thread::JoinHandle<()>>| {
            let _ = stdout_h.join();
            if let Some(h) = stderr_h {
                let _ = h.join();
            }
        };
        let buffer = loop {
            match rx.recv_timeout(POLL) {
                Ok((buffer, true)) => {
                    if buffer.len() > MAX_IMAGE_STDOUT_BYTES {
                        let _ = process.kill();
                        let _ = process.wait();
                        join_pipes(stdout_handle, stderr_handle);
                        return Err(TranscodeError::ImagePipe("stdout exceeded size limit"));
                    }
                    break buffer;
                }
                Ok((_, false)) | Err(RecvTimeoutError::Disconnected) => {
                    // 与取消分支同法回收：FfmpegChild 无 Drop（见下方 wait 注释），
                    // 漏 kill+wait 会在 Windows 上留下阻塞在管道写端的孤儿 ffmpeg
                    let _ = process.kill();
                    let _ = process.wait();
                    join_pipes(stdout_handle, stderr_handle);
                    return Err(TranscodeError::ImagePipe("read stdout failed"));
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.cancel_flag.load(Ordering::Relaxed) {
                        let _ = process.kill();
                        let _ = process.wait(); // 回收子进程（crate 无 Drop）
                        join_pipes(stdout_handle, stderr_handle);
                        return Err(TranscodeError::Cancelled);
                    }
                }
            }
        };
        // 与视频路径同一不变量：退出码才代表成功。解码失败时 stdout 可能只有
        // 半个 PNG，直接交给 oxipng 会把真因报成 "optimize failed"。
        let status_res = self.wait_cancellable(process);
        join_pipes(stdout_handle, stderr_handle);
        let status = status_res?;
        if !status.success() {
            return Err(TranscodeError::FfmpegFailed(status.to_string()));
        }
        self.write_optimized_png(&buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vint_size(len: usize) -> Vec<u8> {
        if len < 0x7F {
            vec![0x80 | (len as u8)]
        } else if len < 0x3FFF {
            vec![0x40 | ((len >> 8) as u8), (len & 0xFF) as u8]
        } else {
            let v = len as u32;
            vec![
                0x10 | ((v >> 24) as u8 & 0x0F),
                ((v >> 16) & 0xFF) as u8,
                ((v >> 8) & 0xFF) as u8,
                (v & 0xFF) as u8,
            ]
        }
    }

    fn ebml_elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&vint_size(payload.len()));
        out.extend_from_slice(payload);
        out
    }

    fn make_webm(segment_children: &[u8], unknown_segment_size: bool) -> Vec<u8> {
        let mut out = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], b"webm");
        out.extend_from_slice(&[0x18, 0x53, 0x80, 0x67]);
        if unknown_segment_size {
            out.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        } else {
            out.extend_from_slice(&vint_size(segment_children.len()));
        }
        out.extend_from_slice(segment_children);
        out
    }

    /// 回归：Duration 落在 >2048 偏移与未知长度 Segment 中时，补丁精确覆写 8 字节。
    #[test]
    fn duration_patch_writes_at_marker_offset() {
        let padding = ebml_elem(&[0xEC], &vec![0u8; 2100]);
        let mut info_payload = ebml_elem(&[0x2A, 0xD7, 0xB1], &1_000_000u32.to_be_bytes());
        let dur_elem = ebml_elem(&[0x44, 0x89], &500f64.to_be_bytes());
        info_payload.extend_from_slice(&dur_elem);
        let info = ebml_elem(&[0x15, 0x49, 0xA9, 0x66], &info_payload);
        let mut seg = Vec::new();
        seg.extend_from_slice(&padding);
        seg.extend_from_slice(&info);
        let data = make_webm(&seg, true);
        let field = find_duration_payload(&data).unwrap();
        assert!(field.offset > 2048);
        assert_eq!(field.len, 8);
        let patched = patch_webm_bytes(data).unwrap();
        assert_eq!(
            &patched[field.offset..field.offset + 8],
            &100f64.to_be_bytes()
        );
    }

    /// 回归：SeekHead 里包含 Cluster ID（1F 43 B6 75）时，Info 里的 Duration 仍须被找到。
    #[test]
    fn duration_patch_skips_seekhead_with_cluster_id() {
        let seek_head = ebml_elem(&[0x11, 0x4D, 0x9B, 0x74], &[0x1F, 0x43, 0xB6, 0x75, 0, 0]);
        let info = ebml_elem(
            &[0x15, 0x49, 0xA9, 0x66],
            &ebml_elem(&[0x44, 0x89], &250f64.to_be_bytes()),
        );
        let mut seg = Vec::new();
        seg.extend_from_slice(&seek_head);
        seg.extend_from_slice(&info);
        let data = make_webm(&seg, false);
        let field = find_duration_payload(&data).unwrap();
        let patched = patch_webm_bytes(data).unwrap();
        assert_eq!(
            &patched[field.offset..field.offset + 8],
            &100f64.to_be_bytes()
        );
    }

    #[test]
    fn duration_patch_rejects_marker_near_eof() {
        let info = ebml_elem(
            &[0x15, 0x49, 0xA9, 0x66],
            &ebml_elem(&[0x44, 0x89], &500f64.to_be_bytes()),
        );
        let mut data = make_webm(&info, true);
        data.truncate(data.len() - 3); // 截断最后 3 字节载荷
        let err = patch_webm_bytes(data).unwrap_err();
        assert!(matches!(err, TranscodeError::DurationPatch(_)));
    }

    #[test]
    fn duration_patch_rejects_missing_marker() {
        let info = ebml_elem(&[0x15, 0x49, 0xA9, 0x66], &[0x2A, 0xD7, 0xB1, 0x81, 1]);
        let data = make_webm(&info, false);
        let err = patch_webm_bytes(data).unwrap_err();
        assert!(matches!(err, TranscodeError::DurationPatch(_)));
    }

    /// 回归：SeekHead / Void / Cluster 载荷里的伪标记不得被改写。
    #[test]
    fn duration_patch_refuses_marker_inside_cluster() {
        let void_fake = ebml_elem(&[0xEC], &[0x44, 0x89, 0x88, 1, 2, 3, 4, 5, 6, 7, 8]);
        let info_no_dur = ebml_elem(&[0x15, 0x49, 0xA9, 0x66], &[0x2A, 0xD7, 0xB1, 0x81, 1]);
        let cluster_fake = ebml_elem(
            &[0x1F, 0x43, 0xB6, 0x75],
            &[0x44, 0x89, 0x88, 1, 2, 3, 4, 5, 6, 7, 8],
        );
        let mut seg = Vec::new();
        seg.extend_from_slice(&void_fake);
        seg.extend_from_slice(&info_no_dur);
        seg.extend_from_slice(&cluster_fake);
        let data = make_webm(&seg, false);
        let err = patch_webm_bytes(data).unwrap_err();
        assert!(matches!(err, TranscodeError::DurationPatch(_)));
    }

    /// 回归：原地补丁只改 Duration 载荷——文件长度与其余字节必须原封不动（兼容 4 字节 float）。
    #[test]
    #[cfg(feature = "desktop")]
    fn duration_patch_in_place_preserves_rest() {
        for (len, payload) in [
            (8usize, 500f64.to_be_bytes().to_vec()),
            (4usize, 500f32.to_be_bytes().to_vec()),
        ] {
            let info = ebml_elem(
                &[0x15, 0x49, 0xA9, 0x66],
                &ebml_elem(&[0x44, 0x89], &payload),
            );
            let mut seg = info;
            seg.extend_from_slice(&ebml_elem(&[0x1F, 0x43, 0xB6, 0x75], &[7u8; 32]));
            let data = make_webm(&seg, false);
            let field = find_duration_payload(&data).unwrap();
            assert_eq!(field.len, len);

            let file = crate::test_support::TempPath::file(&format!("patch_{len}"), "webm");
            std::fs::write(&file, &data).unwrap();
            patch_webm_file(file.path()).unwrap();
            let got = std::fs::read(&file).unwrap();
            assert_eq!(got.len(), data.len());
            if len == 8 {
                assert_eq!(&got[field.offset..field.offset + 8], &100f64.to_be_bytes());
            } else {
                assert_eq!(&got[field.offset..field.offset + 4], &100f32.to_be_bytes());
            }
            assert_eq!(&got[..field.offset], &data[..field.offset]);
            assert_eq!(&got[field.offset + len..], &data[field.offset + len..]);
        }
    }

    /// 回归：设置关掉补丁时产物必须原样保留（不再因缺标记把任务打成 Alert）。
    #[test]
    #[cfg(feature = "desktop")]
    fn duration_patch_disabled_leaves_file_untouched() {
        // 刻意不含标记字节：补丁若仍执行会返回 "not found" 错误
        let data = vec![7u8; 300];
        let file = crate::test_support::TempPath::file("nopatch", "webm");
        std::fs::write(&file, &data).unwrap();
        let mut t = super::super::Transcoder::new(crate::media::MediaFile::new(
            std::path::Path::new("input/clip.mp4"),
        ));
        t.set_output(file.path());
        t.options.duration_patch = false;
        t.run_video().unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), data);
    }

    #[test]
    fn duration_patch_handles_invalid_sizes_malformed_vint_and_4byte_bytes_patch() {
        // 4 字节 float 的内存补丁路径（wasm 共用）
        let info4 = ebml_elem(
            &[0x15, 0x49, 0xA9, 0x66],
            &ebml_elem(&[0x44, 0x89], &500f32.to_be_bytes()),
        );
        let data4 = make_webm(&info4, false);
        let field4 = find_duration_payload(&data4).unwrap();
        assert_eq!(field4.len, 4);
        let patched4 = patch_webm_bytes(data4).unwrap();
        assert_eq!(
            &patched4[field4.offset..field4.offset + 4],
            &100f32.to_be_bytes()
        );

        // 非 4/8 字节的 Duration 元素应明确报 unsupported duration element size
        let info2 = ebml_elem(
            &[0x15, 0x49, 0xA9, 0x66],
            &ebml_elem(&[0x44, 0x89], &[1, 2]),
        );
        let err = patch_webm_bytes(make_webm(&info2, false)).unwrap_err();
        assert!(matches!(
            err,
            TranscodeError::DurationPatch("unsupported duration element size")
        ));

        // 空切片、缺 Segment、非法 VINT 首字节 0x00 均不得 panic 或死循环
        for bad in [
            vec![],
            vec![0x00; 16],
            ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], b"webm"),
            make_webm(&[0x00, 0x00, 0x00, 0x00], false),
        ] {
            assert!(matches!(
                patch_webm_bytes(bad),
                Err(TranscodeError::DurationPatch(_))
            ));
        }
    }
}
