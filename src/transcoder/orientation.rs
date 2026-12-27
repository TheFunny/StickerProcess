//! 显示矩阵（DisplayMatrix）方向解析与纯 Rust 像素旋转/翻转。
//!
//! 静态 libavfilter 未编入 transpose/hflip/vflip，因此在缩放后的输出帧上
//! 按 display matrix 在纯 Rust 中执行 90° 倍数旋转与镜像。

use super::TranscodeError;
use ffmpeg_the_third as ffmpeg;
use ffmpeg_the_third::format::Pixel;
use ffmpeg_the_third::frame::video::Video as VideoFrame;

/// 由 display matrix 推导的轴向旋转/镜像方向（仅支持 90° 倍数与翻转）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Orientation {
    pub(super) swaps_axes: bool,
    flip_x: bool,
    flip_y: bool,
}

impl Orientation {
    pub(super) const IDENTITY: Self = Self {
        swaps_axes: false,
        flip_x: false,
        flip_y: false,
    };

    pub(super) fn is_identity(self) -> bool {
        !self.swaps_axes && !self.flip_x && !self.flip_y
    }

    /// 解析 FFmpeg `AV_PKT_DATA_DISPLAYMATRIX` / `AV_FRAME_DATA_DISPLAYMATRIX`（3×3 定点矩阵）。
    /// `p' = a*p + c*q`, `q' = b*p + d*q`。
    fn from_display_matrix(m: &[i32; 9]) -> Self {
        let (a, b, c, d) = (
            i64::from(m[0]),
            i64::from(m[1]),
            i64::from(m[3]),
            i64::from(m[4]),
        );
        if a.abs() >= b.abs() && d.abs() >= c.abs() && a != 0 && d != 0 {
            Self {
                swaps_axes: false,
                flip_x: a < 0,
                flip_y: d < 0,
            }
        } else if b.abs() > a.abs() && c.abs() > d.abs() && b != 0 && c != 0 {
            Self {
                swaps_axes: true,
                flip_x: c < 0,
                flip_y: b < 0,
            }
        } else {
            Self::IDENTITY
        }
    }

    fn map_point(self, x: usize, y: usize, w: usize, h: usize) -> (usize, usize) {
        if self.swaps_axes {
            let dx = if self.flip_x { h - 1 - y } else { y };
            let dy = if self.flip_y { w - 1 - x } else { x };
            (dx, dy)
        } else {
            let dx = if self.flip_x { w - 1 - x } else { x };
            let dy = if self.flip_y { h - 1 - y } else { y };
            (dx, dy)
        }
    }
}

fn decode_display_matrix(bytes: &[u8]) -> Option<[i32; 9]> {
    if bytes.len() < 36 {
        return None;
    }
    let mut matrix = [0i32; 9];
    let (chunks, _) = bytes.as_chunks::<4>();
    for (slot, chunk) in matrix.iter_mut().zip(chunks) {
        *slot = i32::from_ne_bytes(*chunk);
    }
    Some(matrix)
}

pub(super) fn stream_orientation(stream: &ffmpeg::Stream) -> Option<Orientation> {
    let params = stream.parameters();
    let raw = unsafe { &*params.as_ptr() };
    let sd = unsafe {
        ffmpeg::ffi::av_packet_side_data_get(
            raw.coded_side_data,
            raw.nb_coded_side_data,
            ffmpeg::ffi::AVPacketSideDataType::DISPLAYMATRIX,
        )
    };
    if sd.is_null() {
        return None;
    }
    let bytes = unsafe {
        let sd_ref = &*sd;
        if sd_ref.data.is_null() || sd_ref.size < 36 {
            return None;
        }
        std::slice::from_raw_parts(sd_ref.data, 36)
    };
    decode_display_matrix(bytes).map(|m| Orientation::from_display_matrix(&m))
}

pub(super) fn frame_orientation(frame: &VideoFrame) -> Option<Orientation> {
    let sd = frame.side_data(ffmpeg::frame::side_data::Type::DisplayMatrix)?;
    decode_display_matrix(sd.data()).map(|m| Orientation::from_display_matrix(&m))
}

/// 校验帧平面指针非空且 `linesize > 0`，防止 `VideoFrame::new` 分配失败（OOM）或
/// 负步长底向上帧在 `ffmpeg-the-third` 的 `stride()`/`data()` 里触发 panic/UB。
pub(super) fn positive_linesize(frame: &VideoFrame, plane: usize) -> Option<usize> {
    if plane >= frame.planes() || plane >= 8 {
        return None;
    }
    // Safety: frame.as_ptr() 指向有效 AVFrame，且 plane < 8 处于 data/linesize 定长数组范围内。
    let (raw_ls, ptr) = unsafe {
        let av = &*frame.as_ptr();
        (av.linesize[plane], av.data[plane])
    };
    if ptr.is_null() || raw_ls <= 0 {
        return None;
    }
    usize::try_from(raw_ls).ok()
}

/// 按 `orient` 在纯 Rust 中旋转/翻转各平面像素。
pub(super) fn transform_video_frame(
    src: &VideoFrame,
    orient: Orientation,
) -> Result<VideoFrame, TranscodeError> {
    if src.width() == 0 || src.height() == 0 || src.planes() == 0 {
        return Err(TranscodeError::Filter("empty source video frame".into()));
    }
    let (dst_w, dst_h) = if orient.swaps_axes {
        (src.height(), src.width())
    } else {
        (src.width(), src.height())
    };
    let mut dst = VideoFrame::new(src.format(), dst_w, dst_h);
    if dst.planes() != src.planes() {
        return Err(TranscodeError::Filter(
            "failed to allocate rotated video frame".into(),
        ));
    }
    dst.set_pts(src.pts());
    dst.set_color_space(src.color_space());
    dst.set_color_range(src.color_range());
    dst.set_color_primaries(src.color_primaries());
    dst.set_color_transfer_characteristic(src.color_transfer_characteristic());

    let bpp = match src.format() {
        Pixel::RGBA => 4usize,
        Pixel::YUV420P10LE => 2usize,
        _ => 1usize,
    };
    for p in 0..src.planes() {
        let pw = src.plane_width(p) as usize;
        let ph = src.plane_height(p) as usize;
        let dst_pw = dst.plane_width(p) as usize;
        let dst_ph = dst.plane_height(p) as usize;
        let src_stride = positive_linesize(src, p)
            .ok_or_else(|| TranscodeError::Filter("invalid source frame plane layout".into()))?;
        let dst_stride = positive_linesize(&dst, p).ok_or_else(|| {
            TranscodeError::Filter("failed to allocate rotated frame plane".into())
        })?;
        let src_row_bytes = pw
            .checked_mul(bpp)
            .ok_or_else(|| TranscodeError::Filter("source plane row overflow".into()))?;
        let dst_row_bytes = dst_pw
            .checked_mul(bpp)
            .ok_or_else(|| TranscodeError::Filter("dest plane row overflow".into()))?;
        if src_stride < src_row_bytes || dst_stride < dst_row_bytes {
            return Err(TranscodeError::Filter(
                "plane stride smaller than row".into(),
            ));
        }
        let expected_dst_w = if orient.swaps_axes { ph } else { pw };
        let expected_dst_h = if orient.swaps_axes { pw } else { ph };
        if dst_pw < expected_dst_w || dst_ph < expected_dst_h {
            return Err(TranscodeError::Filter(
                "rotated plane dimension mismatch".into(),
            ));
        }
        let src_data = src.data(p);
        let dst_data = dst.data_mut(p);
        for y in 0..ph {
            for x in 0..pw {
                let (dx, dy) = orient.map_point(x, y, pw, ph);
                let s_off = y * src_stride + x * bpp;
                let d_off = dy * dst_stride + dx * bpp;
                dst_data[d_off..d_off + bpp].copy_from_slice(&src_data[s_off..s_off + bpp]);
            }
        }
    }
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orientation_parses_display_matrix_rotations_and_flips() {
        let mut m = [0i32; 9];
        unsafe { ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), 0.0) };
        let id = Orientation::from_display_matrix(&m);
        assert_eq!(id, Orientation::IDENTITY);
        assert!(id.is_identity());

        // 零/退化矩阵回退 IDENTITY；字节不足 36 返回 None
        assert_eq!(
            Orientation::from_display_matrix(&[0; 9]),
            Orientation::IDENTITY
        );
        assert!(decode_display_matrix(&[0u8; 35]).is_none());
        let raw_bytes: Vec<u8> = m.iter().flat_map(|v| v.to_ne_bytes()).collect();
        assert_eq!(decode_display_matrix(&raw_bytes), Some(m));

        // 90 deg CW: top-left (0,0) -> (h-1, 0)
        unsafe { ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), 90.0) };
        let cw90 = Orientation::from_display_matrix(&m);
        assert!(cw90.swaps_axes);
        assert_eq!(cw90.map_point(0, 0, 4, 2), (1, 0));
        assert_eq!(cw90.map_point(3, 0, 4, 2), (1, 3));
        assert_eq!(cw90.map_point(0, 1, 4, 2), (0, 0));

        // -90 deg (270 CW / 90 CCW): top-left (0,0) -> (0, w-1)
        unsafe { ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), -90.0) };
        let ccw90 = Orientation::from_display_matrix(&m);
        assert!(ccw90.swaps_axes);
        assert_eq!(ccw90.map_point(0, 0, 4, 2), (0, 3));
        assert_eq!(ccw90.map_point(3, 0, 4, 2), (0, 0));

        // 180 deg
        unsafe { ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), 180.0) };
        let rot180 = Orientation::from_display_matrix(&m);
        assert!(!rot180.swaps_axes);
        assert_eq!(rot180.map_point(0, 0, 4, 2), (3, 1));

        // horizontal flip
        unsafe {
            ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), 0.0);
            ffmpeg::ffi::av_display_matrix_flip(m.as_mut_ptr(), 1, 0);
        }
        let hflip = Orientation::from_display_matrix(&m);
        assert_eq!(
            hflip,
            Orientation {
                swaps_axes: false,
                flip_x: true,
                flip_y: false
            }
        );
        assert!(!hflip.is_identity());
        assert_eq!(hflip.map_point(0, 1, 4, 2), (3, 1));

        // vertical flip
        unsafe {
            ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), 0.0);
            ffmpeg::ffi::av_display_matrix_flip(m.as_mut_ptr(), 0, 1);
        }
        let vflip = Orientation::from_display_matrix(&m);
        assert_eq!(
            vflip,
            Orientation {
                swaps_axes: false,
                flip_x: false,
                flip_y: true
            }
        );
        assert_eq!(vflip.map_point(1, 0, 4, 2), (1, 1));
    }

    #[test]
    fn transform_video_frame_rotates_rgba_and_10bit_yuv() {
        // RGBA 4x2 -> 2x4 on 90 CW
        let mut rgba = VideoFrame::new(Pixel::RGBA, 4, 2);
        let stride = rgba.stride(0);
        {
            let data = rgba.data_mut(0);
            data[0..4].copy_from_slice(&[10, 20, 30, 40]);
            data[stride + 3 * 4..stride + 3 * 4 + 4].copy_from_slice(&[50, 60, 70, 80]);
        }
        let mut m = [0i32; 9];
        unsafe { ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), 90.0) };
        let cw90 = Orientation::from_display_matrix(&m);
        let out_rgba = transform_video_frame(&rgba, cw90).unwrap();
        assert_eq!((out_rgba.width(), out_rgba.height()), (2, 4));
        let o_stride = out_rgba.stride(0);
        let o_data = out_rgba.data(0);
        assert_eq!(&o_data[4..8], &[10, 20, 30, 40]);
        assert_eq!(&o_data[3 * o_stride..3 * o_stride + 4], &[50, 60, 70, 80]);

        // YUV420P10LE 4x2 -> 2x4 on 90 CW (2 bytes per sample)
        let mut yuv = VideoFrame::new(Pixel::YUV420P10LE, 4, 2);
        let y_stride = yuv.stride(0);
        yuv.data_mut(0)[0..2].copy_from_slice(&0x0311u16.to_ne_bytes());
        yuv.data_mut(0)[y_stride..y_stride + 2].copy_from_slice(&0x0222u16.to_ne_bytes());
        let out_yuv = transform_video_frame(&yuv, cw90).unwrap();
        assert_eq!((out_yuv.width(), out_yuv.height()), (2, 4));
        let oy = out_yuv.data(0);
        assert_eq!(&oy[2..4], &0x0311u16.to_ne_bytes());
        assert_eq!(&oy[0..2], &0x0222u16.to_ne_bytes());
    }

    #[test]
    fn transform_video_frame_rotates_yuv420p_chroma_and_yuva420p_alpha() {
        let mut m = [0i32; 9];
        unsafe { ffmpeg::ffi::av_display_rotation_set(m.as_mut_ptr(), 90.0) };
        let cw90 = Orientation::from_display_matrix(&m);

        // YUV420P 4x4 (1 byte/sample): U/V chroma planes are 2x2
        let mut yuv = VideoFrame::new(Pixel::YUV420P, 4, 4);
        yuv.data_mut(0)[0] = 0xAA; // Y (0,0) -> (3,0)
        yuv.data_mut(1)[0] = 0xBB; // U (0,0) -> (1,0)
        let v_stride = yuv.stride(2);
        yuv.data_mut(2)[v_stride] = 0xCC; // V (0,1) -> (0,0)
        let out_yuv = transform_video_frame(&yuv, cw90).unwrap();
        assert_eq!((out_yuv.width(), out_yuv.height()), (4, 4));
        assert_eq!(out_yuv.data(0)[3], 0xAA);
        assert_eq!(out_yuv.data(1)[1], 0xBB);
        assert_eq!(out_yuv.data(2)[0], 0xCC);

        // YUVA420P 4x2 vertical flip: verify plane 3 (alpha) flips top <-> bottom
        let vflip = Orientation {
            swaps_axes: false,
            flip_x: false,
            flip_y: true,
        };
        let mut yuva = VideoFrame::new(Pixel::YUVA420P, 4, 2);
        let a_stride = yuva.stride(3);
        yuva.data_mut(3)[1] = 0x42; // (1,0) -> (1,1)
        yuva.data_mut(3)[a_stride + 2] = 0x99; // (2,1) -> (2,0)
        let out_yuva = transform_video_frame(&yuva, vflip).unwrap();
        let oa_stride = out_yuva.stride(3);
        assert_eq!(out_yuva.data(3)[oa_stride + 1], 0x42);
        assert_eq!(out_yuva.data(3)[2], 0x99);

        // 空帧/未分配缓冲返回 Err 而非 panic/abort
        let empty = VideoFrame::empty();
        assert!(transform_video_frame(&empty, cw90).is_err());
        assert_eq!(positive_linesize(&empty, 0), None);
    }
}
