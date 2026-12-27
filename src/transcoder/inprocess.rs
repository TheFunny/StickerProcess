//! 进程内转码（E6 第一阶段）：libav API 解码→滤镜→编码→封装。
//!
//! 与 sidecar 路径（`mod.rs::run_with_progress`）行为对齐：
//! - 码率/系数/CRF/bufsize 语义与 `gen_command` 逐字一致（共享
//!   `effective_duration` / `resolve_factor`）
//! - 滤镜规格与 CLI 字符串逐字一致（含 `flags=lanczos`）
//! - webm 时长补丁对两种路径同样生效（`run_video`）
//! - 取消经 `cancel_flag`：无需 kill 进程，Drop 链自动释放
//!
//! 时间基决策：整条管道统一 1/1000（毫秒）。解码后帧 pts 一次性重缩放到
//! 1/1000，编码器/输出流/滤镜 buffer 参数均以此为基准，mux 前无需再缩放。

use super::command::{VP9_CRF, scale_filter, vp9_bufsize};
use super::orientation::{
    Orientation, frame_orientation, positive_linesize, stream_orientation, transform_video_frame,
};
use super::{TranscodeError, Transcoder};
use crate::media::{MediaType, VideoType};
use ffmpeg_the_third as ffmpeg;
use ffmpeg_the_third::Rational;
use ffmpeg_the_third::codec::threading;
use ffmpeg_the_third::format::Pixel;
use ffmpeg_the_third::frame::video::Video as VideoFrame;
use ffmpeg_the_third::util::mathematics::Rescale;
use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// POSIX EAGAIN（Windows MSVC CRT errno.h / Linux 均为 11；macOS / BSD 为 35，
/// 11 在 Darwin 上是 EDEADLK）。不使用 `std::io::Error::from_raw_os_error`：
/// 在 Windows 上它按 Win32 错误码而非 CRT errno 解释（11 = ERROR_BAD_FORMAT）。
/// 语义：`Error::Other { errno }` 持正向 errno（ffmpeg-the-third 的 From 已归一）。
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const EAGAIN: i32 = 35;
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
const EAGAIN: i32 = 11;

/// 输出流时间基：webm muxer 惯例毫秒。
const OUT_TB: Rational = Rational(1, 1000);

/// libav 全局初始化（进程一次；失败也只试一次，后续报 Decoder 错误）。
static LIBAV_INIT: LazyLock<()> = LazyLock::new(|| {
    let _ = ffmpeg::init();
});

/// 已打开的输入容器与视频解码器元信息（视频与图片管道共用）。
struct VideoInput {
    ictx: ffmpeg::format::context::Input,
    stream_index: usize,
    decoder: ffmpeg::codec::decoder::Video,
    in_tb: Rational,
    sar: Rational,
    stream_orient: Option<Orientation>,
    avg_fps: Option<Rational>,
}

fn open_video_input(
    path: &Path,
    explicit_decoder: Option<&str>,
    multithreaded: bool,
    max_threads: usize,
) -> Result<VideoInput, TranscodeError> {
    let ictx = ffmpeg::format::input(path)?;
    let istream = ictx
        .streams()
        .best(ffmpeg::media::Type::Video)
        .ok_or(TranscodeError::Decoder("no video stream".into()))?;
    let stream_index = istream.index();
    let src_fps = istream.avg_frame_rate();
    let avg_fps = (src_fps.numerator() > 0 && src_fps.denominator() > 0).then_some(src_fps);
    let stream_orient = stream_orientation(&istream);

    let explicit = match explicit_decoder {
        Some(name) => Some(
            ffmpeg::codec::decoder::find_by_name(name)
                .ok_or_else(|| TranscodeError::Decoder(format!("decoder {name} not built in")))?,
        ),
        None => None,
    };
    let mut dec_ctx = ffmpeg::codec::Context::from_parameters(istream.parameters())?;
    if multithreaded {
        let threads = if max_threads > 0 {
            max_threads
        } else {
            std::thread::available_parallelism().map_or(2, |n| n.get())
        };
        dec_ctx.set_threading(threading::Config {
            kind: threading::Type::Frame,
            count: threads,
        });
    }
    // `Decoder::video()` 会按 codec id 重新查找（即原生 vp9），必须用 open_as 指定。
    let decoder = match explicit {
        Some(codec) => dec_ctx.decoder().open_as(codec)?.video()?,
        None => dec_ctx.decoder().video()?,
    };

    // 输入包来自 `ictx.packets()`，其时间基是容器流 `istream.time_base()`；
    // `AVCodecContext::time_base` 在解码端已废弃且部分格式（如 mp4v）会填码流帧率，
    // 优先使用容器流 tb，仅在其无效时回退 decoder tb。
    let in_tb = {
        let tb = istream.time_base();
        if tb.numerator() <= 0 || tb.denominator() <= 0 {
            decoder.time_base()
        } else {
            tb
        }
    };
    let mut sar = decoder.aspect_ratio();
    if sar.numerator() <= 0 || sar.denominator() <= 0 {
        sar = Rational(1, 1);
    }

    Ok(VideoInput {
        ictx,
        stream_index,
        decoder,
        in_tb,
        sar,
        stream_orient,
        avg_fps,
    })
}

/// 按首帧几何信息与方向构建的滤镜图状态（视频与图片管道共用）。
struct FilterPipeline {
    graph: ffmpeg::filter::Graph,
    out_tb: Rational,
    orient: Orientation,
}

fn build_filter_for_frame(
    iframe: &VideoFrame,
    input: &VideoInput,
    target_w: u32,
    target_h: u32,
    target_fps: f64,
    out_pix: Pixel,
) -> Result<FilterPipeline, TranscodeError> {
    let orient = frame_orientation(iframe)
        .or(input.stream_orient)
        .unwrap_or(Orientation::IDENTITY);
    let (sw, sh) = if orient.swaps_axes {
        (target_h, target_w)
    } else {
        (target_w, target_h)
    };
    let scale = scale_filter(sw, sh);
    let spec = video_filter_spec(scale.as_deref(), target_fps);
    let in_w = if iframe.width() > 0 {
        iframe.width()
    } else {
        input.decoder.width()
    };
    let in_h = if iframe.height() > 0 {
        iframe.height()
    } else {
        input.decoder.height()
    };
    let in_pix = if iframe.format() != Pixel::None {
        iframe.format()
    } else {
        input.decoder.format()
    };
    let mut graph = build_graph(
        in_w,
        in_h,
        in_pix,
        input.in_tb,
        input.sar,
        out_pix,
        spec.as_deref(),
    )?;
    let out_tb = sink_time_base(&mut graph, input.in_tb);
    Ok(FilterPipeline {
        graph,
        out_tb,
        orient,
    })
}

enum Vp9EncoderState {
    Pending {
        codec: ffmpeg::Codec,
        video: Box<ffmpeg::codec::encoder::video::Video>,
        opts: ffmpeg::Dictionary,
        out_pix: Pixel,
        fps: Option<Rational>,
    },
    Open(Box<ffmpeg::codec::encoder::video::Encoder>),
    Transitioning,
}

/// 进程内视频转码状态机：惰性建滤镜图、首帧开编码器并写封装头、收包写盘。
struct VideoPipeline<'a> {
    octx: ffmpeg::format::context::Output,
    encoder: Vp9EncoderState,
    filter: Option<FilterPipeline>,
    packet: ffmpeg::Packet,
    oframe: VideoFrame,
    first_pts: Option<i64>,
    last_pts: Option<i64>,
    duration: f64,
    out_pix: Pixel,
    target_w: u32,
    target_h: u32,
    target_fps: f64,
    cancel_flag: &'a AtomicBool,
}

impl<'a> VideoPipeline<'a> {
    fn open_encoder_if_needed(&mut self, sample: &VideoFrame) -> Result<(), TranscodeError> {
        if matches!(self.encoder, Vp9EncoderState::Open(_)) {
            return Ok(());
        }
        let Vp9EncoderState::Pending {
            codec,
            mut video,
            opts,
            out_pix,
            fps,
        } = std::mem::replace(&mut self.encoder, Vp9EncoderState::Transitioning)
        else {
            return Err(TranscodeError::Encoder(
                "encoder state machine corrupted".into(),
            ));
        };
        video.set_width(sample.width());
        video.set_height(sample.height());
        video.set_format(out_pix);
        // 同步首帧色彩元数据，确保 libvpx-vp9 写入正确的色域/范围标签，避免 Full-Range / BT.709 偏色。
        if sample.color_range() != ffmpeg::util::color::Range::Unspecified {
            video.set_color_range(sample.color_range());
        }
        if sample.color_space() != ffmpeg::util::color::Space::Unspecified {
            video.set_colorspace(sample.color_space());
        }
        if sample.color_primaries() != ffmpeg::util::color::Primaries::Unspecified {
            unsafe {
                (*video.as_mut_ptr()).color_primaries = sample.color_primaries().into();
            }
        }
        if sample.color_transfer_characteristic()
            != ffmpeg::util::color::TransferCharacteristic::Unspecified
        {
            unsafe {
                (*video.as_mut_ptr()).color_trc = sample.color_transfer_characteristic().into();
            }
        }
        if let Some(fps) = fps {
            video.set_frame_rate(Some(fps));
        }
        let opened = video.open_with(opts).map_err(map_open_err)?;
        let params = ffmpeg::codec::Parameters::from(&opened);
        let mut ost = self
            .octx
            .add_stream(codec)
            .map_err(|e| TranscodeError::Muxer(e.to_string()))?;
        ost.set_time_base(OUT_TB);
        if let Some(fps) = fps {
            ost.set_avg_frame_rate(fps);
        }
        ost.set_parameters(params);
        self.octx
            .write_header()
            .map_err(|e| TranscodeError::Muxer(e.to_string()))?;
        self.encoder = Vp9EncoderState::Open(Box::new(opened));
        Ok(())
    }

    fn write_packets(&mut self) -> Result<(), TranscodeError> {
        let Vp9EncoderState::Open(encoder) = &mut self.encoder else {
            return Ok(());
        };
        loop {
            match encoder.receive_packet(&mut self.packet) {
                Ok(()) => {
                    self.packet.set_stream(0);
                    self.packet
                        .write_interleaved(&mut self.octx)
                        .map_err(|e| TranscodeError::Muxer(e.to_string()))?;
                }
                // VP9 delay：EOF 即收尾；EAGAIN 表示暂无包
                Err(ffmpeg::Error::Eof) => break,
                Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => break,
                Err(e) => return Err(TranscodeError::Encoder(e.to_string())),
            }
        }
        Ok(())
    }

    fn drain_filter(&mut self, on_progress: &mut impl FnMut(f32)) -> Result<(), TranscodeError> {
        loop {
            if self.cancel_flag.load(Ordering::Relaxed) {
                return Err(TranscodeError::Cancelled);
            }
            let Some(filter) = self.filter.as_mut() else {
                return Ok(());
            };
            let (filter_out_tb, orient) = (filter.out_tb, filter.orient);
            match sink_frame(&mut filter.graph, &mut self.oframe) {
                Ok(()) => {
                    let oriented = if orient.is_identity() {
                        None
                    } else {
                        Some(transform_video_frame(&self.oframe, orient)?)
                    };
                    if let Some(f) = oriented.as_ref() {
                        self.open_encoder_if_needed(f)?;
                    } else {
                        // 先借用自字段再打开编码器：通过短暂拷贝必要尺寸/色彩即可避免双借用冲突，
                        // 或克隆轻量 ref-counted AVFrame（仅增引用计数不拷像素）。
                        let sample = self.oframe.clone();
                        self.open_encoder_if_needed(&sample)?;
                    }

                    // 裁剪片段的起始 PTS 可能远大于 0：以首帧有效 PTS 归零，避免输出携带偏移
                    // 且保证进度条从 0% 平滑推进；VFR/异常源再经 next_pts 保证严格递增。
                    let pts = next_rebased_pts(
                        &mut self.first_pts,
                        self.last_pts,
                        self.oframe.pts(),
                        filter_out_tb,
                        OUT_TB,
                    );
                    self.last_pts = Some(pts);
                    if self.duration > 0.0 {
                        let seconds =
                            pts as f64 * OUT_TB.numerator() as f64 / OUT_TB.denominator() as f64;
                        on_progress((seconds / self.duration).clamp(0.0, 1.0) as f32);
                    }

                    let Vp9EncoderState::Open(encoder) = &mut self.encoder else {
                        return Err(TranscodeError::Encoder("encoder not open".into()));
                    };
                    if let Some(mut f) = oriented {
                        f.set_pts(Some(pts));
                        f.set_kind(ffmpeg::util::picture::Type::None);
                        encoder
                            .send_frame(&f)
                            .map_err(|e| TranscodeError::Encoder(e.to_string()))?;
                    } else {
                        self.oframe.set_pts(Some(pts));
                        // 解码器（apng/png）把每帧标成 I 帧，libvpx 见 I 即强制关键帧，
                        // 整段全 K 帧 → 体积膨胀约 18×。CLI 在编码前同样清为 NONE。
                        self.oframe.set_kind(ffmpeg::util::picture::Type::None);
                        encoder
                            .send_frame(&self.oframe)
                            .map_err(|e| TranscodeError::Encoder(e.to_string()))?;
                    }
                    self.write_packets()?;
                }
                Err(ffmpeg::Error::Eof) => break,
                Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => break,
                Err(e) => return Err(TranscodeError::Filter(e.to_string())),
            }
        }
        Ok(())
    }

    fn push_decoded(
        &mut self,
        iframe: &mut VideoFrame,
        input: &VideoInput,
        on_progress: &mut impl FnMut(f32),
    ) -> Result<(), TranscodeError> {
        // 仅含 DTS 缺 PTS 的流回退 best_effort_timestamp，避免 vf_fps 丢帧或退化成 1000fps。
        if iframe.pts().is_none()
            && let Some(ts) = iframe.timestamp()
        {
            iframe.set_pts(Some(ts));
        }
        if self.filter.is_none() {
            self.filter = Some(build_filter_for_frame(
                iframe,
                input,
                self.target_w,
                self.target_h,
                self.target_fps,
                self.out_pix,
            )?);
        }
        let Some(filter) = self.filter.as_mut() else {
            return Err(TranscodeError::Filter(
                "filter graph not initialized".into(),
            ));
        };
        push_frame(&mut filter.graph, iframe).map_err(|e| TranscodeError::Filter(e.to_string()))?;
        self.drain_filter(on_progress)
    }

    fn finish(mut self, on_progress: &mut impl FnMut(f32)) -> Result<(), TranscodeError> {
        let Some(filter) = self.filter.as_mut() else {
            return Err(TranscodeError::Decoder("no frame decoded".into()));
        };
        push_flush(&mut filter.graph).map_err(|e| TranscodeError::Filter(e.to_string()))?;
        self.drain_filter(on_progress)?;
        let Vp9EncoderState::Open(encoder) = &mut self.encoder else {
            return Err(TranscodeError::Decoder("no filtered frame".into()));
        };
        encoder
            .send_eof()
            .map_err(|e| TranscodeError::Encoder(e.to_string()))?;
        self.write_packets()?;
        self.octx
            .write_trailer()
            .map_err(|e| TranscodeError::Muxer(e.to_string()))?;
        Ok(())
    }
}

impl Transcoder {
    /// 进程内转码：解码→滤镜→编码→封装，帧循环内检查 cancel_flag。
    /// on_progress 以帧 pts / 输入时长上报（0..=1）。
    pub fn run_inprocess(
        &mut self,
        mut on_progress: impl FnMut(f32),
    ) -> Result<(), TranscodeError> {
        LazyLock::force(&LIBAV_INIT);
        let media_type = self
            .media_file
            .r#type()
            .ok_or(TranscodeError::InvalidMediaType)?;
        match media_type {
            MediaType::Video(v_type) => {
                self.run_inprocess_video(v_type, &mut on_progress)?;
                // 与 sidecar 路径一致：写盘后打时长补丁（第一阶段两种路径都生效）
                self.run_video()
            }
            MediaType::Image(_) => {
                let raw = self.encode_image_rgba()?;
                self.write_optimized_png(&raw)
            }
        }
    }

    /// 视频管道：解码 → 滤镜 → 编码（首帧开编码器）→ 写包 → drain → trailer。
    fn run_inprocess_video(
        &mut self,
        v_type: VideoType,
        on_progress: &mut impl FnMut(f32),
    ) -> Result<(), TranscodeError> {
        let (duration, target_bitrate) = self.video_bitrate(&v_type)?;
        let out_pix = pixel_of(v_type.pix_fmt());

        let input_path = self
            .media_file
            .path()
            .ok_or(TranscodeError::InvalidInputPath)?
            .to_path_buf();
        let mut input = open_video_input(
            &input_path,
            self.media_file.webm_decoder(),
            true,
            self.options.max_threads,
        )?;

        // 输出流的平均帧率：强制 fps 优先，否则沿用源流
        let fps = if self.options.target_fps > 0.0 {
            Some(fps_rational(self.options.target_fps))
        } else {
            input.avg_fps
        };

        // 编码器（open 推迟到首帧：宽高以滤镜输出为准）
        let codec = ffmpeg::codec::encoder::find_by_name("libvpx-vp9")
            .ok_or(TranscodeError::EncoderNotFound("libvpx-vp9"))?;
        let enc_ctx = ffmpeg::codec::Context::new_with_codec(codec);
        let mut enc_video = enc_ctx.encoder().video()?;
        // webm muxer 需要全局头（open 时生成 extradata 供 copy_parameters）
        enc_video.set_flags(ffmpeg::codec::Flags::GLOBAL_HEADER);
        enc_video.set_time_base(OUT_TB);
        enc_video.set_bit_rate(target_bitrate as usize);
        let opts = vp9_encoder_opts(target_bitrate, self.options.max_threads);

        let out_path = self
            .get_output()
            .ok_or(TranscodeError::OutputNotSet)?
            .clone();
        let octx = ffmpeg::format::output_as(&out_path, "webm")
            .map_err(|e| TranscodeError::Muxer(e.to_string()))?;

        let mut pipeline = VideoPipeline {
            octx,
            encoder: Vp9EncoderState::Pending {
                codec,
                video: Box::new(enc_video),
                opts,
                out_pix,
                fps,
            },
            filter: None,
            packet: ffmpeg::Packet::empty(),
            oframe: VideoFrame::empty(),
            first_pts: None,
            last_pts: None,
            duration,
            out_pix,
            target_w: self.options.target_width,
            target_h: self.options.target_height,
            target_fps: self.options.target_fps,
            cancel_flag: &self.cancel_flag,
        };

        let mut iframe = VideoFrame::empty();
        let mut decoded_frames = 0u64;
        let stream_index = input.stream_index;

        // 逐包解码并送入滤镜/编码管道
        while let Some(res) = input.ictx.packets().next() {
            let (stream, ipacket) = res.map_err(|e| TranscodeError::Decoder(e.to_string()))?;
            if stream.index() != stream_index {
                continue;
            }
            if self.cancel_flag.load(Ordering::Relaxed) {
                return Err(TranscodeError::Cancelled);
            }
            input
                .decoder
                .send_packet(&ipacket)
                .map_err(|e| TranscodeError::Decoder(e.to_string()))?;
            loop {
                match input.decoder.receive_frame(&mut iframe) {
                    Ok(()) => {
                        decoded_frames += 1;
                        pipeline.push_decoded(&mut iframe, &input, on_progress)?;
                    }
                    Err(ffmpeg::Error::Eof) => break,
                    Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => break,
                    Err(e) => return Err(TranscodeError::Decoder(e.to_string())),
                }
            }
        }

        // 解码器 drain → 滤镜 flush → 编码器 EOF flush → 写 trailer
        input
            .decoder
            .send_eof()
            .map_err(|e| TranscodeError::Decoder(e.to_string()))?;
        loop {
            match input.decoder.receive_frame(&mut iframe) {
                Ok(()) => {
                    decoded_frames += 1;
                    pipeline.push_decoded(&mut iframe, &input, on_progress)?;
                }
                Err(ffmpeg::Error::Eof) => break,
                Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => break,
                Err(e) => return Err(TranscodeError::Decoder(e.to_string())),
            }
        }
        if decoded_frames == 0 {
            return Err(TranscodeError::Decoder("no frame decoded".into()));
        }
        pipeline.finish(on_progress)
    }

    /// 图片管道：解码首帧 → 滤镜(RGBA) → 纯 Rust PNG 编码进内存 → oxipng → 写盘。
    fn encode_image_rgba(&mut self) -> Result<Vec<u8>, TranscodeError> {
        let input_path = self
            .media_file
            .path()
            .ok_or(TranscodeError::InvalidInputPath)?
            .to_path_buf();
        let frame = decode_first_frame_rgba(
            &input_path,
            self.options.target_width,
            self.options.target_height,
            self.media_file.webm_decoder(),
            Some(&self.cancel_flag),
        )?;
        // 后续由 write_optimized_png 走 oxipng 重压，此处 Fast 压缩即可，同时免去对 libav png 编码器的依赖
        encode_rgba_frame_to_png(&frame, png::Compression::Fast)
    }

    /// oxipng 无损优化（preset 4）→ 若仍超图片体积上限，自动调色板量化并再优化 → 写盘。
    /// sidecar `run_image` 同样复用。
    pub(super) fn write_optimized_png(&mut self, raw: &[u8]) -> Result<(), TranscodeError> {
        if self.cancel_flag.load(Ordering::Relaxed) {
            return Err(TranscodeError::Cancelled);
        }
        let mut option = oxipng::Options::from_preset(4);
        option.strip = oxipng::StripChunks::Safe;
        option.optimize_alpha = true;
        let optimized = oxipng::optimize_from_memory(raw, &option)
            .map_err(|_| TranscodeError::ImagePipe("optimize failed"))?;
        if self.cancel_flag.load(Ordering::Relaxed) {
            return Err(TranscodeError::Cancelled);
        }
        let max_bytes = (self.options.image_max_size_kb as usize).saturating_mul(1024);
        let final_png = if max_bytes > 0 && optimized.len() > max_bytes {
            super::png_quant::shrink_png_to_limit(
                &optimized,
                max_bytes,
                Some(&self.cancel_flag),
                |candidate| {
                    oxipng::optimize_from_memory(candidate, &option)
                        .unwrap_or_else(|_| candidate.to_vec())
                },
            )?
            .unwrap_or(optimized)
        } else {
            optimized
        };
        self.store_output(final_png)
    }
}

/// 解码输入首帧、按目标尺寸缩放并转为 RGBA，应用 EXIF/容器旋转方向（静态图转码与视频缩略图共用）。
fn decode_first_frame_rgba(
    path: &Path,
    target_w: u32,
    target_h: u32,
    explicit_decoder: Option<&str>,
    cancel_flag: Option<&AtomicBool>,
) -> Result<VideoFrame, TranscodeError> {
    let mut input = open_video_input(path, explicit_decoder, false, 1)?;
    let mut iframe = VideoFrame::empty();
    let mut oframe = VideoFrame::empty();
    // 先解码首帧再建滤镜图：EXIF / 容器旋转与实际像素格式可能在首帧才确定
    let mut got = false;
    let stream_index = input.stream_index;
    for res in input.ictx.packets() {
        let (stream, ipacket) = res.map_err(|e| TranscodeError::Decoder(e.to_string()))?;
        if stream.index() != stream_index {
            continue;
        }
        if cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(TranscodeError::Cancelled);
        }
        input
            .decoder
            .send_packet(&ipacket)
            .map_err(|e| TranscodeError::Decoder(e.to_string()))?;
        match input.decoder.receive_frame(&mut iframe) {
            Ok(()) => {
                got = true;
                break;
            }
            Err(ffmpeg::Error::Eof) => break,
            Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => {}
            Err(e) => return Err(TranscodeError::Decoder(e.to_string())),
        }
    }
    if !got {
        input
            .decoder
            .send_eof()
            .map_err(|e| TranscodeError::Decoder(e.to_string()))?;
        match input.decoder.receive_frame(&mut iframe) {
            Ok(()) => got = true,
            Err(ffmpeg::Error::Eof) => {}
            Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => {}
            Err(e) => return Err(TranscodeError::Decoder(e.to_string())),
        }
    }
    if !got {
        return Err(TranscodeError::Decoder("no frame decoded".into()));
    }

    let mut filter = build_filter_for_frame(&iframe, &input, target_w, target_h, 0.0, Pixel::RGBA)?;
    push_frame(&mut filter.graph, &iframe).map_err(|e| TranscodeError::Filter(e.to_string()))?;
    push_flush(&mut filter.graph).map_err(|e| TranscodeError::Filter(e.to_string()))?;

    let mut out_frame = None;
    loop {
        match sink_frame(&mut filter.graph, &mut oframe) {
            Ok(()) => out_frame = Some(oframe.clone()),
            Err(ffmpeg::Error::Eof) => break,
            Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => break,
            Err(e) => return Err(TranscodeError::Filter(e.to_string())),
        }
    }
    let out_frame = out_frame.ok_or(TranscodeError::Filter("no filtered frame".into()))?;
    if filter.orient.is_identity() {
        Ok(out_frame)
    } else {
        transform_video_frame(&out_frame, filter.orient)
    }
}

/// 将 `Pixel::RGBA` 帧编码为 8-bit RGBA PNG（行步长紧凑时零拷贝）。
fn encode_rgba_frame_to_png(
    frame: &VideoFrame,
    compression: png::Compression,
) -> Result<Vec<u8>, TranscodeError> {
    let w = frame.width();
    let h = frame.height();
    if w == 0 || h == 0 {
        return Err(TranscodeError::Encoder("empty RGBA frame".into()));
    }
    // 必须在调用 frame.data(0) 之前校验指针非空且 linesize > 0，防负步长底向上帧触发 UB/panic。
    let stride = positive_linesize(frame, 0)
        .ok_or_else(|| TranscodeError::Encoder("invalid or negative RGBA linesize".into()))?;
    let data = frame.data(0);
    let row_bytes = (w as usize)
        .checked_mul(4)
        .ok_or_else(|| TranscodeError::Encoder("RGBA frame row overflow".into()))?;
    let total_bytes = row_bytes
        .checked_mul(h as usize)
        .ok_or_else(|| TranscodeError::Encoder("RGBA frame size overflow".into()))?;
    let last_row_end = (h as usize - 1)
        .checked_mul(stride)
        .and_then(|off| off.checked_add(row_bytes))
        .ok_or_else(|| TranscodeError::Encoder("RGBA frame stride overflow".into()))?;
    if stride < row_bytes || data.len() < last_row_end {
        return Err(TranscodeError::Encoder(
            "invalid RGBA frame buffer layout".into(),
        ));
    }

    let pixels: Cow<'_, [u8]> = if stride == row_bytes {
        Cow::Borrowed(&data[..total_bytes])
    } else {
        let mut packed = Vec::with_capacity(total_bytes);
        for y in 0..h as usize {
            let start = y * stride;
            packed.extend_from_slice(&data[start..start + row_bytes]);
        }
        Cow::Owned(packed)
    };

    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(compression);
        let mut writer = encoder
            .write_header()
            .map_err(|e| TranscodeError::Encoder(e.to_string()))?;
        writer
            .write_image_data(&pixels)
            .map_err(|e| TranscodeError::Encoder(e.to_string()))?;
    }
    Ok(png_bytes)
}

/// 解码输入文件首帧并缩放到 `max_dim×max_dim` 内，返回轻量 RGBA PNG 字节（供桌面任务行缩略图使用）。
/// WebM 输入复用 `MediaFile::webm_decoder()`（`libvpx-vp9`/`libvpx`）以保留透明通道，避免透明底变黑。
pub fn render_video_thumbnail(path: &Path, max_dim: u32) -> Result<Vec<u8>, TranscodeError> {
    LazyLock::force(&LIBAV_INIT);
    let dim = max_dim.clamp(16, 256);
    let decoder = crate::media::MediaFile::new(path).webm_decoder();
    let frame = decode_first_frame_rgba(path, dim, dim, decoder, None)?;
    encode_rgba_frame_to_png(&frame, png::Compression::Fast)
}

/// 共享 pix_fmt 字符串 → libav 像素格式枚举。`VideoType::pix_fmt` 返回字符串是
/// 因为 CLI 与浏览器 glue 都按名字要格式；这里把它翻译回 libav 的类型。
fn pixel_of(pix_fmt: &str) -> Pixel {
    match pix_fmt {
        "yuv420p10" => Pixel::YUV420P10LE,
        // 其余取值（yuva420p）由 VideoType::pix_fmt 保证
        _ => Pixel::YUVA420P,
    }
}

/// 拼接视频滤镜链（scale + 可选 fps）；两者均无时返回 None（仅做像素格式转换）。
fn video_filter_spec(scale: Option<&str>, target_fps: f64) -> Option<String> {
    match (scale, target_fps > 0.0) {
        (Some(s), true) => Some(format!("{s},fps={target_fps}")),
        (Some(s), false) => Some(s.to_string()),
        (None, true) => Some(format!("fps={target_fps}")),
        (None, false) => None,
    }
}

/// 组装滤镜图：buffer → [spec →] format=<out_pix> → buffersink。
/// 中间滤镜经 Parser 挂接手工 add 的 buffer/buffersink（the-third 惯用法）。
fn build_graph(
    in_w: u32,
    in_h: u32,
    in_pix: Pixel,
    in_tb: Rational,
    in_sar: Rational,
    out_pix: Pixel,
    spec: Option<&str>,
) -> Result<ffmpeg::filter::Graph, TranscodeError> {
    let mut graph = ffmpeg::filter::Graph::new();
    let buffer = ffmpeg::filter::find("buffer")
        .ok_or(TranscodeError::Filter("filter 'buffer' not found".into()))?;
    let in_pix_name = in_pix.descriptor().map_or("none", |d| d.name());
    graph
        .add(
            &buffer,
            "in",
            &format!(
                "video_size={in_w}x{in_h}:pix_fmt={in_pix_name}:time_base={}/{}:pixel_aspect={}/{}",
                in_tb.numerator(),
                in_tb.denominator(),
                in_sar.numerator(),
                in_sar.denominator(),
            ),
        )
        .map_err(|e| TranscodeError::Filter(e.to_string()))?;
    let buffersink = ffmpeg::filter::find("buffersink").ok_or(TranscodeError::Filter(
        "filter 'buffersink' not found".into(),
    ))?;
    graph
        .add(&buffersink, "out", "")
        .map_err(|e| TranscodeError::Filter(e.to_string()))?;
    // buffersink 的 pix_fmts 选项限定输出像素格式
    graph
        .get("out")
        .ok_or_else(|| TranscodeError::Filter("filter 'out' not found".into()))?
        .set_pixel_format(out_pix);
    // spec 挂到 "in" 的输出 pad 与 "out" 的输入 pad 之间；无 spec 时只做格式转换
    let out_pix_name = out_pix.descriptor().map_or("none", |d| d.name());
    let filter_desc = match spec {
        Some(s) => format!("{s},format={out_pix_name}"),
        None => format!("format={out_pix_name}"),
    };
    graph
        .output("in", 0)
        .and_then(|p| p.input("out", 0))
        .and_then(|p| p.parse(&filter_desc))
        .map_err(|e| TranscodeError::Filter(e.to_string()))?;
    graph
        .validate()
        .map_err(|e| TranscodeError::Filter(e.to_string()))?;
    Ok(graph)
}

/// 送一帧进滤镜 source（每次重新 get，借用模型不允许长期持有 Source）。
fn push_frame(graph: &mut ffmpeg::filter::Graph, frame: &VideoFrame) -> Result<(), ffmpeg::Error> {
    graph
        .get("in")
        .ok_or(ffmpeg::Error::FilterNotFound)?
        .source()
        .add(frame)
}

/// 结束滤镜输入（av_buffersrc_add_frame(null)）。
fn push_flush(graph: &mut ffmpeg::filter::Graph) -> Result<(), ffmpeg::Error> {
    graph
        .get("in")
        .ok_or(ffmpeg::Error::FilterNotFound)?
        .source()
        .flush()
}

/// 从滤镜图拉一帧（每次重新 get）。
fn sink_frame(
    graph: &mut ffmpeg::filter::Graph,
    frame: &mut VideoFrame,
) -> Result<(), ffmpeg::Error> {
    graph
        .get("out")
        .ok_or(ffmpeg::Error::FilterNotFound)?
        .sink()
        .frame(frame)
}

/// 取滤镜图输出端（buffersink）的实际时间基：
/// `fps` 滤镜会把输出端时间基改为 `1 / target_fps`，`oframe.pts()` 落在该基下。
fn sink_time_base(graph: &mut ffmpeg::filter::Graph, fallback: Rational) -> Rational {
    let Some(out) = graph.get("out") else {
        return fallback;
    };
    let raw = unsafe { ffmpeg::ffi::av_buffersink_get_time_base(out.as_ptr()) };
    if raw.num > 0 && raw.den > 0 {
        Rational(raw.num, raw.den)
    } else {
        fallback
    }
}

/// 构建 libvpx-vp9 编码器 AVOption 字典：
/// - `bufsize`（非结构体字段名 `rc_buffer_size`）：VBV 缓冲大小，与 sidecar/wasm 对齐
/// - `threads`：配合 `row-mt=1` 启用多线程编码（`max_threads == 0` 取本机并发核数）
fn vp9_encoder_opts(target_bitrate: u32, max_threads: usize) -> ffmpeg::Dictionary {
    let threads = if max_threads > 0 {
        max_threads
    } else {
        std::thread::available_parallelism().map_or(2, |n| n.get())
    };
    let mut opts = ffmpeg::Dictionary::new();
    opts.set("crf", VP9_CRF.to_string());
    opts.set("row-mt", "1");
    opts.set("bufsize", vp9_bufsize(target_bitrate).to_string());
    opts.set("threads", threads.to_string());
    opts
}

/// 编码器 open 失败映射：EncoderNotFound 单列（本机无 libvpx 时显式报错，
/// 不静默回退 sidecar），其余归 Encoder。
fn map_open_err(e: ffmpeg::Error) -> TranscodeError {
    if matches!(e, ffmpeg::Error::EncoderNotFound) {
        TranscodeError::EncoderNotFound("libvpx-vp9")
    } else {
        TranscodeError::Encoder(e.to_string())
    }
}

/// fps → Rational（毫秒精度，最低 1/1000 防小正数取整成 0）。
fn fps_rational(fps: f64) -> Rational {
    Rational(((fps * 1000.0).round() as i32).max(1), 1000)
}

/// 下一帧输出 pts：重缩放到输出时间基，并钳位为严格递增（last+1ms）。
/// None-pts 帧回退 last+1（首帧 0）。VFR/异常源的时间戳损坏防线。
fn next_pts(last: Option<i64>, pts: Option<i64>, from: Rational, to: Rational) -> i64 {
    match pts {
        Some(p) => {
            let scaled = p.rescale(from, to);
            last.map_or(scaled, |lp| scaled.max(lp.saturating_add(1)))
        }
        None => last.map_or(0, |lp| lp.saturating_add(1)),
    }
}

/// 先按首帧有效 PTS 归零，再调用 [`next_pts`] 重缩放到输出时间基。
fn next_rebased_pts(
    first_pts: &mut Option<i64>,
    last: Option<i64>,
    pts: Option<i64>,
    from: Rational,
    to: Rational,
) -> i64 {
    let rebased = pts.map(|p| {
        let base = *first_pts.get_or_insert(p);
        p.saturating_sub(base)
    });
    next_pts(last, rebased, from, to)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcoder::Engine;

    #[test]
    fn vp9_encoder_opts_uses_bufsize_and_threads() {
        let opts = vp9_encoder_opts(1_000_000, 3);
        assert_eq!(opts.get("crf"), Some("26"));
        assert_eq!(opts.get("row-mt"), Some("1"));
        assert_eq!(opts.get("bufsize"), Some("1500000"));
        assert_eq!(opts.get("rc_buffer_size"), None);
        assert_eq!(opts.get("threads"), Some("3"));

        let auto = vp9_encoder_opts(1_000_000, 0);
        let threads: usize = auto.get("threads").unwrap().parse().unwrap();
        assert!(threads >= 1);
    }

    #[test]
    fn fps_rational_millisecond_precision() {
        assert_eq!(fps_rational(25.0), Rational(25_000, 1000));
        assert_eq!(fps_rational(29.97), Rational(29_970, 1000));
        assert_eq!(fps_rational(0.0001), Rational(1, 1000));
    }

    #[test]
    fn video_filter_spec_combines_scale_and_fps() {
        assert_eq!(
            video_filter_spec(Some("scale=100:100"), 30.0).as_deref(),
            Some("scale=100:100,fps=30")
        );
        assert_eq!(
            video_filter_spec(Some("scale=100:100"), 0.0).as_deref(),
            Some("scale=100:100")
        );
        assert_eq!(video_filter_spec(None, 30.0).as_deref(), Some("fps=30"));
        assert_eq!(video_filter_spec(None, 0.0), None);
    }
    #[test]
    fn next_pts_monotonic_and_rescale() {
        let tb_in = Rational(1, 90000);
        // 正常重缩放：90000 基下 9000 → 100ms
        assert_eq!(next_pts(None, Some(9000), tb_in, OUT_TB), 100);
        // 回退 pts：None → last+1
        assert_eq!(next_pts(Some(100), None, tb_in, OUT_TB), 101);
        // 首帧 None-pts → 0
        assert_eq!(next_pts(None, None, tb_in, OUT_TB), 0);
        // 回退/重复帧钳位为 last+1（严格递增）
        assert_eq!(next_pts(Some(100), Some(90), tb_in, OUT_TB), 101);
        assert_eq!(next_pts(Some(100), Some(100), tb_in, OUT_TB), 101);
        // i64::MAX 不溢出/不回绕
        assert_eq!(next_pts(Some(i64::MAX), None, tb_in, OUT_TB), i64::MAX);
        assert_eq!(
            next_pts(Some(i64::MAX), Some(9000), tb_in, OUT_TB),
            i64::MAX
        );

        // 非零起始 PTS（如裁剪片段从 10s 开始）自动归零
        let mut first = None;
        let p0 = next_rebased_pts(&mut first, None, Some(900_000), tb_in, OUT_TB);
        let p1 = next_rebased_pts(&mut first, Some(p0), Some(909_000), tb_in, OUT_TB);
        assert_eq!(p0, 0);
        assert_eq!(p1, 100);
    }

    /// libav 集成冒烟：需 FFMPEG_DIR/PATH 环境与本地样本，手动 `cargo test -- --ignored`。
    /// 不做大小/时长断言——A/B 对比由人工完成。
    #[test]
    #[ignore]
    fn inprocess_video_smoke() {
        let input = std::env::var("SMOKE_INPUT").unwrap_or_else(|_| "input/1.mp4".into());
        let output = crate::test_support::TempPath::file("e6_smoke", "webm");
        let mut t = Transcoder::new(crate::media::MediaFile::new(std::path::Path::new(&input)));
        t.media_file.probe().unwrap();
        t.set_output(output.path());
        t.run_inprocess(|_| {}).unwrap();
        assert!(std::fs::metadata(output.path()).unwrap().len() > 0);
    }

    #[test]
    #[ignore]
    fn inprocess_gif_smoke() {
        let output = crate::test_support::TempPath::file("e6_gif", "webm");
        let mut t = Transcoder::new(crate::media::MediaFile::new(std::path::Path::new(
            "input/1.gif",
        )));
        t.media_file.probe().unwrap();
        t.set_output(output.path());
        t.run_inprocess(|_| {}).unwrap();
        assert!(std::fs::metadata(output.path()).unwrap().len() > 0);
    }

    #[test]
    #[ignore]
    fn inprocess_image_smoke() {
        let output = crate::test_support::TempPath::file("e6_img", "png");
        let mut t = Transcoder::new(crate::media::MediaFile::new(std::path::Path::new(
            "input/2024-04-10-315.png",
        )));
        t.media_file.probe().unwrap();
        t.set_output(output.path());
        t.run_inprocess(|_| {}).unwrap();
        assert!(std::fs::metadata(output.path()).unwrap().len() > 0);
    }

    #[test]
    fn zero_frame_video_is_rejected() {
        let input = crate::test_support::TempPath::file("empty", "mp4");
        let output = crate::test_support::TempPath::file("empty_out", "webm");
        // Y4M keeps width/height/pixel format in its header, so the MP4-named
        // fixture still has a valid video stream while exposing zero packets.
        std::fs::write(&input, crate::test_support::make_y4m(16, 16, 25, 0)).unwrap();

        let mut t = Transcoder::new(crate::media::MediaFile::new(input.path()));
        t.media_file.set_duration(1.0);
        t.media_file.probe().unwrap();
        t.set_output(output.path());
        let err = t.run_inprocess(|_| {}).unwrap_err();
        assert!(
            matches!(&err, TranscodeError::Decoder(message) if message == "no frame decoded"),
            "unexpected error: {err:?}"
        );
        assert!(
            std::fs::metadata(&output)
                .map(|meta| meta.len() == 0)
                .unwrap_or(true)
        );
    }

    #[test]
    fn inprocess_video_synthetic_roundtrip() {
        let input = crate::test_support::TempPath::file("synth_in", "mp4");
        let output = crate::test_support::TempPath::file("synth_out", "webm");

        // 10 frames of 32x32 4:2:0 YUV at 25fps
        std::fs::write(&input, crate::test_support::make_y4m(32, 32, 25, 10)).unwrap();

        let mut t = Transcoder::new(crate::media::MediaFile::new(input.path()));
        t.media_file.set_duration(0.4);
        t.media_file.probe().unwrap();
        t.set_output(output.path());
        t.run_inprocess(|_| {}).unwrap();

        let size = std::fs::metadata(&output).unwrap().len();
        assert!(size > 0, "encoded webm must be non-empty");
        let ictx = ffmpeg::format::input(output.path()).unwrap();
        assert!(ictx.streams().best(ffmpeg::media::Type::Video).is_some());
    }

    #[test]
    fn inprocess_force_fps_preserves_duration() {
        let input = crate::test_support::TempPath::file("fps_in", "mp4");
        let output = crate::test_support::TempPath::file("fps_out", "webm");

        // 50 frames at 25fps = 2.0s
        std::fs::write(&input, crate::test_support::make_y4m(32, 32, 25, 50)).unwrap();

        let mut t = Transcoder::new(crate::media::MediaFile::new(input.path()));
        t.media_file.set_duration(2.0);
        t.media_file.probe().unwrap();
        t.options.target_fps = 10.0;
        t.options.duration_patch = false;
        t.set_output(output.path());
        t.run_inprocess(|_| {}).unwrap();

        let mut ictx = ffmpeg::format::input(output.path()).unwrap();
        let stream = ictx.streams().best(ffmpeg::media::Type::Video).unwrap();
        let stream_index = stream.index();
        let tb = f64::from(stream.time_base());
        let mut packets = 0usize;
        let mut max_pts_sec = 0.0f64;
        for (s, p) in ictx.packets().flatten() {
            if s.index() == stream_index {
                packets += 1;
                if let Some(pts) = p.pts() {
                    max_pts_sec = max_pts_sec.max(pts as f64 * tb);
                }
            }
        }
        assert!(
            (18..=22).contains(&packets),
            "expected ~20 packets at 10fps over 2s, got {packets}"
        );
        assert!(
            (1.5..=2.5).contains(&max_pts_sec),
            "expected max packet pts ~1.9s, got {max_pts_sec}s"
        );
    }

    #[test]
    fn inprocess_image_synthetic_roundtrip() {
        let input = crate::test_support::TempPath::file("img_in", "png");
        let output = crate::test_support::TempPath::file("img_out", "png");

        // 64x32 RGBA PNG: left half transparent, right half opaque red
        let (w, h) = (64u32, 32u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                if x < w / 2 {
                    rgba.extend_from_slice(&[0, 0, 0, 0]);
                } else {
                    rgba.extend_from_slice(&[220, 40, 60, 255]);
                }
            }
        }
        let src_png = crate::test_support::encode_rgba_png(w, h, &rgba);
        std::fs::write(&input, &src_png).unwrap();

        let mut t = Transcoder::new(crate::media::MediaFile::new(input.path()));
        t.media_file.probe().unwrap();
        t.options.target_width = 32;
        t.options.target_height = 32;
        t.set_output(output.path());
        t.run_inprocess(|_| {}).unwrap();
        t.check_size().unwrap();

        assert!(t.size_factor.is_none());
        let out_bytes = std::fs::read(output.path()).unwrap();
        let mut decoder = png::Decoder::new(std::io::Cursor::new(&out_bytes));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (32, 16));
        assert_eq!(info.color_type, png::ColorType::Rgba);
        // Far-left stays transparent, far-right stays opaque
        assert_eq!(buf[3], 0);
        assert_eq!(buf[(31 * 4) + 3], 255);
    }

    #[test]
    fn inprocess_video_respects_cancel_flag() {
        let input = crate::test_support::TempPath::file("cancel_in", "mp4");
        let output = crate::test_support::TempPath::file("cancel_out", "webm");
        std::fs::write(&input, crate::test_support::make_y4m(32, 32, 25, 20)).unwrap();

        let mut t = Transcoder::new(crate::media::MediaFile::new(input.path()));
        t.media_file.set_duration(0.8);
        t.media_file.probe().unwrap();
        t.set_output(output.path());
        let cancel = std::sync::Arc::clone(&t.cancel_flag);
        let err = t
            .run_inprocess(|_| {
                cancel.store(true, Ordering::Relaxed);
            })
            .unwrap_err();
        assert!(
            matches!(err, TranscodeError::Cancelled),
            "expected Cancelled, got {err:?}"
        );
    }

    #[test]
    fn inprocess_image_quantizes_when_exceeding_max_size() {
        let input = crate::test_support::TempPath::file("quant_in", "png");
        let output = crate::test_support::TempPath::file("quant_out", "png");

        let (w, h) = (128u32, 128u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        let mut state: u32 = 0x1234_5678;
        for y in 0..h {
            for x in 0..w {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                if x < 16 && y < 16 {
                    rgba.extend_from_slice(&[0, 0, 0, 0]);
                } else {
                    rgba.extend_from_slice(&[
                        ((state >> 24) & 0xFF) as u8,
                        ((state >> 16) & 0xFF) as u8,
                        ((state >> 8) & 0xFF) as u8,
                        255,
                    ]);
                }
            }
        }
        let src_png = crate::test_support::encode_rgba_png(w, h, &rgba);
        assert!(src_png.len() > 30_000, "fixture should exceed 16 KB limit");
        std::fs::write(&input, &src_png).unwrap();

        let mut t = Transcoder::new(crate::media::MediaFile::new(input.path()));
        t.media_file.probe().unwrap();
        t.options.target_width = 0;
        t.options.target_height = 0;
        t.options.image_max_size_kb = 16;
        t.set_output(output.path());
        t.run_inprocess(|_| {}).unwrap();
        t.check_size().unwrap();

        let out_bytes = std::fs::read(output.path()).unwrap();
        assert!(
            out_bytes.len() <= 16 * 1024,
            "expected quantized PNG <= 16 KiB, got {} bytes",
            out_bytes.len()
        );
        let mut decoder = png::Decoder::new(std::io::Cursor::new(&out_bytes));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (128, 128));
        assert_eq!(
            buf[3], 0,
            "top-left transparent region must stay transparent"
        );
    }

    /// Force FPS 双引擎帧数对齐：sidecar `-r` 与 inprocess `fps` 滤镜应产出
    /// 相同帧数（用 ffprobe 计数；无 ffprobe 时跳过）。需 ffmpeg CLI 在 PATH。
    #[test]
    #[ignore]
    fn force_fps_frame_count_matches_sidecar() {
        let ffprobe = |path: &str| -> Option<u64> {
            let out = std::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-count_frames",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=nb_read_frames",
                    "-of",
                    "csv=p=0",
                    path,
                ])
                .output()
                .ok()?;
            String::from_utf8_lossy(&out.stdout).trim().parse().ok()
        };
        let run = |engine: Engine, prefix: &str| -> crate::test_support::TempPath {
            let out = crate::test_support::TempPath::file(prefix, "webm");
            let mut t = Transcoder::new(crate::media::MediaFile::new(std::path::Path::new(
                "input/1.mp4",
            )));
            t.media_file.probe().unwrap();
            t.options.target_fps = 15.0;
            t.set_output(out.path());
            t.run_with_progress(engine, |_| {}).unwrap();
            out
        };
        let a = run(Engine::Inprocess, "fps_inproc");
        let b = run(Engine::Sidecar, "fps_side");
        let (fa, fb) = (
            ffprobe(a.path().to_str().unwrap()),
            ffprobe(b.path().to_str().unwrap()),
        );
        match (fa, fb) {
            (Some(fa), Some(fb)) => {
                println!("force_fps frames: inprocess={fa} sidecar={fb}");
                assert_eq!(fa, fb, "frame count mismatch: inprocess={fa} sidecar={fb}")
            }
            _ => eprintln!("ffprobe unavailable, skipped frame count assert"),
        }
    }
}
