//! ffmpeg 命令生成（`Transcoder::gen_command`）与码率/系数纯函数。
//!
//! 纯函数独立出来以便脱离 ffmpeg 进程单测（E6）。

use super::{TranscodeError, Transcoder};
#[cfg(feature = "desktop")]
use crate::media::MediaType;
use crate::media::VideoType;
#[cfg(feature = "desktop")]
use ffmpeg_sidecar::command::FfmpegCommand;

/// 默认视频目标体积上限（KB），也是 Telegram 动态贴纸上限。
pub const DEFAULT_VIDEO_MAX_SIZE_KB: u32 = 256;

/// 默认静态图目标体积上限（KB），也是 Telegram 静态贴纸上限。
pub const DEFAULT_IMAGE_MAX_SIZE_KB: u32 = 512;

/// VP9 恒定质量模式的目标质量（越低质量越高、体积越大；三引擎唯一出处）。
pub(super) const VP9_CRF: u32 = 26;

/// `-bufsize` 与 `-b:v` 的比值（解码器缓冲时长，越大码率越平稳；三引擎唯一出处）。
pub(super) const BUFSIZE_RATIO: f64 = 1.5;

/// 按码率计算 VP9 `-bufsize`（bps；sidecar / inprocess / ffmpeg-wasm 共用）。
/// FFmpeg 的 `bufsize` AVOption 为有符号 32 位整型（最大 `i32::MAX`），必须封顶
/// 防止高上限短视频或极短片段触发 `Result too large` 报错。
pub(super) fn vp9_bufsize(bitrate: u32) -> u32 {
    (f64::from(bitrate) * BUFSIZE_RATIO)
        .floor()
        .clamp(0.0, i32::MAX as f64) as u32
}

/// 默认目标分辨率（px），也是 Telegram 贴纸标准单边尺寸。
pub const DEFAULT_RESOLUTION: u32 = 512;

/// 缩放滤镜规格：桌面双引擎（sidecar CLI / inprocess 滤镜图）与 web ffmpeg.wasm 唯一出处。
///
/// - `(w, h)` 均 > 0：等比适配 `w×h` 框（`force_original_aspect_ratio=decrease`）
/// - 仅宽 > 0：定宽、高按比例自动（`scale=w:-1`）
/// - 仅高 > 0：定高、宽按比例自动（`scale=-1:h`）
/// - 均为 0：保持原分辨率（`None`，不加缩放滤镜）
pub(super) fn scale_filter(width: u32, height: u32) -> Option<String> {
    match (width, height) {
        (0, 0) => None,
        (w, 0) => Some(format!("scale={w}:-1:flags=lanczos")),
        (0, h) => Some(format!("scale=-1:{h}:flags=lanczos")),
        (w, h) => Some(format!(
            "scale={w}:{h}:force_original_aspect_ratio=decrease:flags=lanczos"
        )),
    }
}

/// 时长→默认系数表（设置面板的出厂值，也是 `Transcoder::new` 的初值）。
pub const DEFAULT_DURATION_FACTORS: [f64; 6] = [1.2, 1.1, 1.0, 0.9, 0.8, 0.7];

/// 目标码率 = 目标体积比特数 / 视频时长。
pub(super) fn target_bitrate_bps(duration: f64, max_size_kb: u32) -> f64 {
    f64::from(max_size_kb.max(1)) * 1024.0 * 8.0 / duration
}

/// 时长→默认系数查表，区间固定：<1s, <2s, <3s, <5s, <8s, ≥8s。
pub fn default_factor(duration: f64, table: &[f64; 6]) -> f64 {
    let [f1, f2, f3, f5, f8, f8p] = *table;
    match duration {
        ..1f64 => f1,
        ..2f64 => f2,
        ..3f64 => f3,
        ..5f64 => f5,
        ..8f64 => f8,
        8f64.. => f8p,
        _ => 1.0, // NaN 等无效值（与旧实现一致）
    }
}

/// 量化后码率的最小非零值（bps），保证不会因极低预算输出 0。
const MIN_QUANTIZED_BITRATE_BPS: u32 = 10;

/// 传给 libvpx-vp9 的最低目标码率（bps）：`-b:v 0 -crf 26` 会让编码器退回无码率上限模式。
const MIN_VIDEO_BITRATE_BPS: u32 = 1_000;

/// 码率 × 系数后量化到 10 的倍数（ffmpeg `-b:v` 取整数）。
///
/// 非有限或非正输入退回 `MIN_QUANTIZED_BITRATE_BPS`，防止溢出或归零。
pub(super) fn quantized_bitrate(base_bps: f64, factor: f64) -> u32 {
    let raw = base_bps * factor;
    if !raw.is_finite() || raw <= 0.0 {
        return MIN_QUANTIZED_BITRATE_BPS;
    }
    let clamped = raw.min(u32::MAX as f64) as u32;
    (clamped / 10 * 10).max(MIN_QUANTIZED_BITRATE_BPS)
}

/// 把 ffmpeg 进度行的 `time`（如 `00:03:29.04`）解析为秒数；解析失败返回 0。
/// 桌面专属：进度行来自 sidecar 的 stderr，web 端进度由 JS 直接给比例。
#[cfg(feature = "desktop")]
pub fn parse_progress_time(time: &str) -> f64 {
    let mut seconds = 0f64;
    for part in time.trim().split(':') {
        let value = part.parse::<f64>().unwrap_or(0.0);
        seconds = seconds * 60.0 + value;
    }
    seconds
}
impl Transcoder {
    /// 实际参与码率计算的时长（秒）：探测时长；非有限或 <=0 视为无效。
    pub(super) fn effective_duration(&self) -> Result<f64, TranscodeError> {
        let duration = self
            .media_file
            .duration()
            .ok_or(TranscodeError::InvalidDuration)?;
        if !duration.is_finite() || duration <= 0.0 {
            return Err(TranscodeError::InvalidDuration);
        }
        Ok(duration)
    }

    /// 求值码率系数：惰性初始化默认系数（查表）+ GIF 0.75 patch（程序内固定值，非设置项）。
    pub(super) fn resolve_factor(&mut self, duration: f64, v_type: &VideoType) -> f64 {
        let mut factor = match self.size_factor {
            Some(factor) => factor,
            None => {
                let factor = default_factor(duration, &self.options.duration_factors);
                self.size_factor = Some(factor);
                factor
            }
        };
        if let VideoType::Gif = v_type {
            factor *= 0.75;
        }
        factor
    }

    /// 视频码率链（三引擎唯一出处）：effective_duration → resolve_factor →
    /// quantized_bitrate。返回 (参与计算的时长, b:v)——inprocess 进度也要时长。
    /// AGENTS 不变量：sidecar / inprocess / web 必须码率一致，改这里，别复制。
    pub(super) fn video_bitrate(
        &mut self,
        v_type: &VideoType,
    ) -> Result<(f64, u32), TranscodeError> {
        let duration = self.effective_duration()?;
        let factor = self.resolve_factor(duration, v_type);
        let bitrate = quantized_bitrate(
            target_bitrate_bps(duration, self.options.video_max_size_kb),
            factor,
        )
        .max(MIN_VIDEO_BITRATE_BPS);
        Ok((duration, bitrate))
    }
}

#[cfg(feature = "desktop")]
/// 给本地文件路径加 `file:` 协议前缀，防止：
/// 1. 以 `-` 开头的相对输出路径被 ffmpeg 当作 CLI 选项解析；
/// 2. 含 `:` 的相对文件名（如 `12:30.mp4`、`concat:a|b.mp4`）被 AVIO 误判为协议；
/// 3. 同时保持 `OsString` 透传，避免 Unix 非 UTF-8 路径无谓失败。
fn ffmpeg_local_path(path: &std::path::Path) -> std::ffi::OsString {
    let mut out = std::ffi::OsString::from("file:");
    out.push(path.as_os_str());
    out
}

#[cfg(feature = "desktop")]
impl Transcoder {
    pub(super) fn gen_command(&mut self) -> Result<FfmpegCommand, TranscodeError> {
        let mut command = match crate::sidecar_probe::SidecarProbe::probe() {
            Some(probe) => FfmpegCommand::new_with_path(&probe.exe),
            None => FfmpegCommand::new(),
        };
        // 输入侧解码器必须在 `-i` 之前（input option）；仅 webm 有值（见 MediaFile::webm_decoder）
        if let Some(decoder) = self.media_file.webm_decoder() {
            command.args(["-c:v", decoder]);
        }
        let input_path = self
            .media_file
            .path()
            .ok_or(TranscodeError::InvalidInputPath)?;
        command.input(ffmpeg_local_path(input_path));
        if let Some(vf) = scale_filter(self.options.target_width, self.options.target_height) {
            command.args(["-filter:v", vf.as_str()]);
        }
        command.overwrite();
        if let MediaType::Video(v_type) = self
            .media_file
            .r#type()
            .ok_or(TranscodeError::InvalidMediaType)?
        {
            let (_, target_bitrate) = self.video_bitrate(&v_type)?;
            if self.options.target_fps > 0.0 {
                command.args(["-r", &self.options.target_fps.to_string()]);
            }
            command
                .no_audio()
                .arg("-sn")
                .codec_video("libvpx-vp9")
                .pix_fmt(v_type.pix_fmt())
                .crf(VP9_CRF)
                .args(["-b:v", &target_bitrate.to_string()])
                .args(["-bufsize", &vp9_bufsize(target_bitrate).to_string()])
                .args(["-row-mt", "1"]);
            if self.options.max_threads > 0 {
                command.args(["-threads", &self.options.max_threads.to_string()]);
            }
            let output_path = self
                .media_file
                .output()
                .ok_or(TranscodeError::InvalidOutputPath)?;
            command
                .format("webm")
                .output(ffmpeg_local_path(output_path));
        } else {
            command
                .args(["-frames:v", "1"])
                .codec_video("png")
                .format("image2")
                .pipe_stdout();
        };
        Ok(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factor_table_band_edges() {
        // 左闭右开区间：边界值落在更高一档
        assert_eq!(default_factor(0.999, &DEFAULT_DURATION_FACTORS), 1.2);
        assert_eq!(default_factor(1.0, &DEFAULT_DURATION_FACTORS), 1.1);
        assert_eq!(default_factor(2.0, &DEFAULT_DURATION_FACTORS), 1.0);
        assert_eq!(default_factor(3.0, &DEFAULT_DURATION_FACTORS), 0.9);
        assert_eq!(default_factor(5.0, &DEFAULT_DURATION_FACTORS), 0.8);
        assert_eq!(default_factor(8.0, &DEFAULT_DURATION_FACTORS), 0.7);
        assert_eq!(default_factor(60.0, &DEFAULT_DURATION_FACTORS), 0.7);
    }

    #[test]
    fn factor_table_uses_custom_values() {
        let table = [2.0, 2.0, 2.0, 2.0, 2.0, 2.0];
        assert_eq!(default_factor(0.5, &table), 2.0);
    }

    #[test]
    fn bitrate_base_matches_sticker_budget() {
        // 256KB*8/1s = 2097152 bps
        assert_eq!(target_bitrate_bps(1.0, 256), 2_097_152.0);
        assert!((target_bitrate_bps(2.0, 256) - 1_048_576.0).abs() < f64::EPSILON);
        // 跟随自定义体积上限按比例缩放
        assert_eq!(target_bitrate_bps(1.0, 512), 4_194_304.0);
        assert_eq!(target_bitrate_bps(1.0, 128), 1_048_576.0);
    }

    #[test]
    fn video_bitrate_scales_with_video_max_size_kb() {
        use crate::media::MediaFile;
        let mut t_default = Transcoder::new(MediaFile::from_bytes(vec![1], "a.mp4".into()));
        t_default.media_file.set_duration(2.0);
        let (_, bv_256) = t_default.video_bitrate(&VideoType::Mp4).unwrap();

        let mut t_double = Transcoder::new(MediaFile::from_bytes(vec![1], "a.mp4".into()));
        t_double.media_file.set_duration(2.0);
        t_double.options.video_max_size_kb = 512;
        let (_, bv_512) = t_double.video_bitrate(&VideoType::Mp4).unwrap();

        let mut t_half = Transcoder::new(MediaFile::from_bytes(vec![1], "a.mp4".into()));
        t_half.media_file.set_duration(2.0);
        t_half.options.video_max_size_kb = 128;
        let (_, bv_128) = t_half.video_bitrate(&VideoType::Mp4).unwrap();

        assert_eq!(bv_256, 1_048_570);
        assert_eq!(bv_512, 2_097_150);
        assert_eq!(bv_128, 524_280);
    }

    #[test]
    fn bitrate_quantized_to_tens() {
        // 2097152 * 1.0 → as u32 截断后再取 10 的倍数
        assert_eq!(quantized_bitrate(2_097_152.0, 1.0), 2_097_150);
        assert_eq!(quantized_bitrate(100.0, 1.0), 100);
        assert_eq!(quantized_bitrate(105.0, 1.0), 100);
        assert_eq!(quantized_bitrate(1.0, 1.0), MIN_QUANTIZED_BITRATE_BPS);
        assert_eq!(quantized_bitrate(0.0, 1.0), MIN_QUANTIZED_BITRATE_BPS);
        assert_eq!(quantized_bitrate(f64::NAN, 1.0), MIN_QUANTIZED_BITRATE_BPS);
        assert_eq!(quantized_bitrate(1e20, 1.0), u32::MAX / 10 * 10);
    }

    #[test]
    fn vp9_bufsize_clamps_to_i32_max() {
        assert_eq!(vp9_bufsize(1_000_000), 1_500_000);
        assert_eq!(vp9_bufsize(2_000_000_000), i32::MAX as u32);
        assert_eq!(vp9_bufsize(u32::MAX), i32::MAX as u32);
    }

    #[test]
    fn video_bitrate_never_drops_to_zero_on_long_clips() {
        use crate::media::MediaFile;
        let mut t = Transcoder::new(MediaFile::from_bytes(vec![1], "long.mp4".into()));
        t.media_file.set_duration(36_000.0);
        t.size_factor = Some(0.05);
        let (_, bitrate) = t.video_bitrate(&VideoType::Mp4).unwrap();
        assert!(bitrate >= MIN_VIDEO_BITRATE_BPS, "got {bitrate}");
    }

    #[test]
    #[cfg(feature = "desktop")] // parse_progress_time 是 sidecar 进度解析（桌面专属）
    fn progress_time_parses() {
        assert!((parse_progress_time("00:00:01.00") - 1.0).abs() < 1e-9);
        assert!((parse_progress_time("00:03:29.04") - 209.04).abs() < 1e-9);
        assert_eq!(parse_progress_time("garbage"), 0.0);
    }

    #[test]
    fn web_gif_bitrate_math() {
        use crate::media::MediaFile;
        let mut t = Transcoder::new(MediaFile::from_bytes(vec![1, 2, 3], "a.gif".into()));
        t.media_file.set_duration(2.0);
        // 直接断言三引擎唯一出处本身——旧版手工串联 effective_duration →
        // resolve_factor → quantized_bitrate，链的接线/顺序改坏测试照样绿
        let (duration, bitrate) = t.video_bitrate(&VideoType::Gif).unwrap();
        assert!((duration - 2.0).abs() < f64::EPSILON);
        // duration=2.0 落 <3s 档（因子 1.0）→ 256KB*8/2s * 1.0 * 0.75(gif) = 786432
        // 量化到 10 的倍数 → 786430
        assert_eq!(bitrate, 786_430);
    }

    /// 链的出口：真正进 ffmpeg 命令的 -b:v / -bufsize（= b:v × 1.5）必须与
    /// video_bitrate 的结果一致——链算对但没接进命令，旧测试发现不了。
    #[test]
    #[cfg(feature = "desktop")]
    fn gen_command_emits_bitrate_and_bufsize() {
        use crate::media::{MediaFile, MediaType};
        use std::path::Path;
        // Path 源（gen_command 要 input path）+ 已分配输出（要 output path）
        let mut t = Transcoder::new(MediaFile::new(Path::new("a.mp4")));
        t.media_file.set_duration(2.0);
        t.set_output("out/a.webm");
        let MediaType::Video(v_type) = t.media_file.r#type().expect("mp4 types as video") else {
            panic!("mp4 must be a video type");
        };
        // 先跑一次码率链固定 size_factor；gen_command 内部重跑会复用同一因子
        let (_, bv) = t.video_bitrate(&v_type).unwrap();
        let cmd = t.gen_command().unwrap();
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let pos = args.iter().position(|a| a == "-b:v").expect("-b:v present");
        assert_eq!(args[pos + 1], bv.to_string());
        let pos = args
            .iter()
            .position(|a| a == "-bufsize")
            .expect("-bufsize present");
        assert_eq!(args[pos + 1], (bv as f64 * BUFSIZE_RATIO).to_string());
    }

    #[test]
    #[cfg(feature = "desktop")]
    fn gen_command_uses_detected_sidecar_path() {
        use crate::media::MediaFile;
        use std::path::Path;

        let mut t = Transcoder::new(MediaFile::new(Path::new("a.mp4")));
        t.media_file.set_duration(1.0);
        t.set_output("out/a.webm");
        let mut command = t.gen_command().unwrap();
        let program = command.as_inner().get_program();
        match crate::sidecar_probe::SidecarProbe::probe() {
            Some(probe) => assert_eq!(program, probe.exe.as_os_str()),
            None => assert_eq!(program, std::ffi::OsStr::new("ffmpeg")),
        }
    }

    #[test]
    fn scale_filter_covers_all_modes() {
        assert_eq!(
            scale_filter(512, 512).as_deref(),
            Some("scale=512:512:force_original_aspect_ratio=decrease:flags=lanczos")
        );
        assert_eq!(
            scale_filter(1280, 720).as_deref(),
            Some("scale=1280:720:force_original_aspect_ratio=decrease:flags=lanczos")
        );
        assert_eq!(
            scale_filter(512, 0).as_deref(),
            Some("scale=512:-1:flags=lanczos")
        );
        assert_eq!(
            scale_filter(0, 512).as_deref(),
            Some("scale=-1:512:flags=lanczos")
        );
        assert_eq!(scale_filter(0, 0), None);
    }

    #[test]
    #[cfg(feature = "desktop")]
    fn gen_command_respects_resolution_and_skips_when_zero() {
        use crate::media::MediaFile;
        use std::path::Path;

        let args_of = |w: u32, h: u32, input: &str, out: &str| -> Vec<String> {
            let mut t = Transcoder::new(MediaFile::new(Path::new(input)));
            t.media_file.set_duration(1.0);
            t.options.target_width = w;
            t.options.target_height = h;
            t.set_output(out);
            let cmd = t.gen_command().unwrap();
            cmd.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };

        let is_vf_flag = |a: &String| a == "-filter" || a == "-filter:v" || a == "-vf";

        let custom = args_of(100, 100, "a.mp4", "out/a.webm");
        let pos = custom
            .iter()
            .position(is_vf_flag)
            .expect("scale filter flag present");
        assert_eq!(
            custom[pos + 1],
            "scale=100:100:force_original_aspect_ratio=decrease:flags=lanczos"
        );

        let keep_video = args_of(0, 0, "a.mp4", "out/a.webm");
        assert!(
            !keep_video.iter().any(is_vf_flag),
            "0x0 video must omit scale filter: {keep_video:?}"
        );

        let keep_image = args_of(0, 0, "a.png", "out/a.png");
        assert!(
            !keep_image.iter().any(is_vf_flag),
            "0x0 image must omit scale filter: {keep_image:?}"
        );
    }

    #[test]
    #[cfg(feature = "desktop")]
    fn gen_command_emits_threads_only_when_bounded() {
        use crate::media::MediaFile;
        use std::path::Path;

        let mut auto_t = Transcoder::new(MediaFile::new(Path::new("a.mp4")));
        auto_t.media_file.set_duration(1.0);
        auto_t.set_output("out/a.webm");
        let auto_args: Vec<String> = auto_t
            .gen_command()
            .unwrap()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!auto_args.iter().any(|a| a == "-threads"));

        let mut capped = Transcoder::new(MediaFile::new(Path::new("a.mp4")));
        capped.media_file.set_duration(1.0);
        capped.options.max_threads = 3;
        capped.set_output("out/a.webm");
        let capped_args: Vec<String> = capped
            .gen_command()
            .unwrap()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let pos = capped_args
            .iter()
            .position(|a| a == "-threads")
            .expect("-threads must be emitted when max_threads > 0");
        assert_eq!(capped_args[pos + 1], "3");
    }

    #[test]
    fn factor_bufsize_and_duration_edge_cases() {
        use crate::media::MediaFile;

        assert_eq!(default_factor(f64::NAN, &DEFAULT_DURATION_FACTORS), 1.0);
        assert_eq!(vp9_bufsize(0), 0);
        assert_eq!(vp9_bufsize(u32::MAX), i32::MAX as u32);

        let mut t = Transcoder::new(MediaFile::from_bytes(vec![1], "a.mp4".into()));
        assert!(matches!(
            t.effective_duration(),
            Err(TranscodeError::InvalidDuration)
        ));
        t.media_file.set_duration(0.0);
        assert!(matches!(
            t.effective_duration(),
            Err(TranscodeError::InvalidDuration)
        ));
        t.media_file.set_duration(-2.5);
        assert!(matches!(
            t.effective_duration(),
            Err(TranscodeError::InvalidDuration)
        ));
        t.media_file.set_duration(f64::INFINITY);
        t.media_file.set_duration(f64::NAN);
        assert!(matches!(
            t.effective_duration(),
            Err(TranscodeError::InvalidDuration)
        ));

        #[cfg(feature = "desktop")]
        {
            assert!((parse_progress_time(" 01:02:03.50 ") - 3723.5).abs() < 1e-9);
            assert_eq!(parse_progress_time(""), 0.0);
            assert_eq!(parse_progress_time("N/A"), 0.0);
        }
    }

    #[test]
    #[cfg(feature = "desktop")]
    fn gen_command_handles_webm_decoder_fps_and_image_stdout() {
        use crate::media::MediaFile;
        use std::path::Path;

        // 含 V_VP9 CodecID 元素的临时 webm：-c:v libvpx-vp9 必须放在 -i 之前（保留 alpha）
        let webm = crate::test_support::TempPath::file("cmd_vp9", "webm");
        let mut header = vec![0x16, 0x54, 0xAE, 0x6B, 0x86, 0x85];
        header.extend_from_slice(b"V_VP9");
        std::fs::write(&webm, &header).unwrap();

        let mut vt = Transcoder::new(MediaFile::new(webm.path()));
        vt.media_file.set_duration(2.0);
        vt.options.target_fps = 15.0;
        vt.set_output("out/a.webm");
        let vargs: Vec<String> = vt
            .gen_command()
            .unwrap()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        let in_pos = vargs.iter().position(|a| a == "-i").expect("-i present");
        let dec_pos = vargs
            .iter()
            .position(|a| a == "-c:v")
            .expect("input -c:v present");
        assert!(dec_pos < in_pos, "webm decoder must precede -i: {vargs:?}");
        assert_eq!(vargs[dec_pos + 1], "libvpx-vp9");

        let fps_pos = vargs.iter().position(|a| a == "-r").expect("-r present");
        assert_eq!(vargs[fps_pos + 1], "15");
        let pix_pos = vargs
            .iter()
            .position(|a| a == "-pix_fmt")
            .expect("-pix_fmt present");
        assert_eq!(vargs[pix_pos + 1], "yuva420p");
        assert!(vargs.iter().any(|a| a == "-sn"));
        assert!(vargs.iter().any(|a| a == "-filter:v"));

        // 静态图路径：输出单帧 png / image2 到 stdout 管道，不带视频参数
        let mut it = Transcoder::new(MediaFile::new(Path::new("pic.png")));
        let iargs: Vec<String> = it
            .gen_command()
            .unwrap()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let frames_pos = iargs
            .iter()
            .position(|a| a == "-frames:v")
            .expect("image -frames:v present");
        assert_eq!(iargs[frames_pos + 1], "1");
        let codec_pos = iargs
            .iter()
            .position(|a| a == "-c:v")
            .expect("image -c:v present");
        assert_eq!(iargs[codec_pos + 1], "png");
        let fmt_pos = iargs
            .iter()
            .position(|a| a == "-f")
            .expect("image -f present");
        assert_eq!(iargs[fmt_pos + 1], "image2");
        assert_eq!(
            iargs.last().map(String::as_str),
            Some("-"),
            "image path must pipe PNG to stdout: {iargs:?}"
        );
        assert!(!iargs.iter().any(|a| a == "-b:v" || a == "-an"));
    }

    #[test]
    #[cfg(feature = "desktop")]
    fn gen_command_prefixes_local_paths_with_file_protocol() {
        use crate::media::MediaFile;
        use std::path::Path;

        let mut t = Transcoder::new(MediaFile::new(Path::new("-12:30.mp4")));
        t.media_file.set_duration(1.0);
        t.set_output("-out/concat:a.webm");
        let args: Vec<String> = t
            .gen_command()
            .unwrap()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let in_pos = args.iter().position(|a| a == "-i").expect("-i present");
        assert_eq!(args[in_pos + 1], "file:-12:30.mp4");
        assert_eq!(
            args.last().map(String::as_str),
            Some("file:-out/concat:a.webm")
        );
    }
}
