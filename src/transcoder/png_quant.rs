//! 静态图超限自动兜底：纯 Rust RGBA Median-Cut 调色板量化 → 8-bit Indexed PNG。
//!
//! 桌面端（`oxipng` 无损后仍超限）与网页端（Canvas 无损 PNG 超限）共用同一实现：
//! - 未超限时绝不介入（保持 100% 无损）；
//! - 超限时按 `256 → 128 → 64 → 32 → 16` 色阶梯量化并附轻度 Floyd-Steinberg 抖动，
//!   全透明像素（`a == 0`）单独归并到槽 0 且不参与误差扩散，避免边缘渗色；
//! - 一旦达标立即停止，兼顾画质与体积。

use super::TranscodeError;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};

/// 量化色数阶梯：优先保画质，逐档压体积直到落入上限。
const COLOR_STEPS: [usize; 5] = [256, 128, 64, 32, 16];

fn is_cancelled(cancel_flag: Option<&AtomicBool>) -> bool {
    cancel_flag.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// 当 `png_bytes` 超过 `max_bytes` 时，按色数阶梯生成 Indexed PNG 并经 `optimize` 后处理。
///
/// 返回 `Ok(Some(best))` 表示产出了更小的 PNG（达标即早停）；若原本就未超限、解码失败、
/// 或量化后未能更小，返回 `Ok(None)`（调用方保留原无损产物）；取消时立即返回
/// `Err(TranscodeError::Cancelled)`。
pub(super) fn shrink_png_to_limit(
    png_bytes: &[u8],
    max_bytes: usize,
    cancel_flag: Option<&AtomicBool>,
    mut optimize: impl FnMut(&[u8]) -> Vec<u8>,
) -> Result<Option<Vec<u8>>, TranscodeError> {
    if is_cancelled(cancel_flag) {
        return Err(TranscodeError::Cancelled);
    }
    if max_bytes == 0 || png_bytes.len() <= max_bytes {
        return Ok(None);
    }
    let Some((width, height, rgba)) = decode_rgba8(png_bytes) else {
        return Ok(None);
    };
    let mut best: Option<Vec<u8>> = None;

    for &max_colors in &COLOR_STEPS {
        if is_cancelled(cancel_flag) {
            return Err(TranscodeError::Cancelled);
        }
        let palette = build_palette(&rgba, max_colors);
        if palette.is_empty() {
            continue;
        }
        let indices = map_pixels_dithered(
            &rgba,
            width as usize,
            height as usize,
            &palette,
            cancel_flag,
        )?;
        if is_cancelled(cancel_flag) {
            return Err(TranscodeError::Cancelled);
        }
        let Some(raw) = encode_indexed_png(width, height, &palette, &indices) else {
            continue;
        };
        let candidate = optimize(&raw);
        let better = best
            .as_ref()
            .is_none_or(|prev| candidate.len() < prev.len());
        if better && candidate.len() < png_bytes.len() {
            let under_limit = candidate.len() <= max_bytes;
            best = Some(candidate);
            if under_limit {
                return Ok(best);
            }
        }
    }
    Ok(best)
}

/// 解码任意合法 PNG 为 RGBA8 像素流。
fn decode_rgba8(png_bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let pixel_count = (info.width as usize).checked_mul(info.height as usize)?;
    let mut rgba = Vec::with_capacity(pixel_count.checked_mul(4)?);

    match info.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(bytes),
        png::ColorType::Rgb => {
            for px in bytes.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for px in bytes.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in bytes {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        png::ColorType::Indexed => return None,
    }
    Some((info.width, info.height, rgba))
}

#[derive(Clone, Copy)]
struct ColorSample {
    rgba: [u8; 4],
    count: u32,
}

/// 对非透明像素做直方图归并后执行 Median-Cut，最多返回 `max_colors` 个调色板项。
/// 若图含全透明像素（`a == 0`），固定占用索引 0（`[0, 0, 0, 0]`）。
fn build_palette(rgba: &[u8], max_colors: usize) -> Vec<[u8; 4]> {
    use std::collections::HashMap;

    let max_colors = max_colors.clamp(2, 256);
    let mut has_transparent = false;
    // 先把高 5/6 位打包成 key 控制内存与排序速度，同时累加精确均值
    let mut hist: HashMap<u32, ([u64; 4], u32)> = HashMap::new();
    for px in rgba.as_chunks::<4>().0 {
        if px[3] == 0 {
            has_transparent = true;
            continue;
        }
        // 6-bit RGB + 5-bit A 粗归并（单图 512x512 最多 ~262k 像素，桶数通常几千）
        let key = (u32::from(px[0] >> 2) << 17)
            | (u32::from(px[1] >> 2) << 11)
            | (u32::from(px[2] >> 2) << 5)
            | u32::from(px[3] >> 3);
        let entry = hist.entry(key).or_insert(([0; 4], 0));
        entry.0[0] += u64::from(px[0]);
        entry.0[1] += u64::from(px[1]);
        entry.0[2] += u64::from(px[2]);
        entry.0[3] += u64::from(px[3]);
        entry.1 += 1;
    }

    let samples: Vec<ColorSample> = hist
        .into_values()
        .map(|(sum, count)| {
            let c = u64::from(count);
            ColorSample {
                rgba: [
                    ((sum[0] + c / 2) / c) as u8,
                    ((sum[1] + c / 2) / c) as u8,
                    ((sum[2] + c / 2) / c) as u8,
                    ((sum[3] + c / 2) / c) as u8,
                ],
                count,
            }
        })
        .collect();

    let mut palette = Vec::with_capacity(max_colors);
    if has_transparent {
        palette.push([0, 0, 0, 0]);
    }
    let budget = max_colors.saturating_sub(palette.len());
    if samples.is_empty() || budget == 0 {
        if palette.is_empty() {
            palette.push([0, 0, 0, 255]);
        }
        return palette;
    }
    if samples.len() <= budget {
        palette.extend(samples.into_iter().map(|s| s.rgba));
        return palette;
    }

    // Median-Cut：每次选跨度最大的桶沿最大通道按像素计数中位切分
    let mut boxes: Vec<Vec<ColorSample>> = vec![samples];
    while boxes.len() < budget {
        let Some((best_idx, split_ch)) = boxes
            .iter()
            .enumerate()
            .filter(|(_, b)| b.len() > 1)
            .filter_map(|(i, b)| {
                let (ch, range) = widest_channel(b);
                (range > 0).then_some((i, ch, u64::from(range) * total_count(b)))
            })
            .max_by_key(|&(_, _, score)| score)
            .map(|(i, ch, _)| (i, ch))
        else {
            break;
        };

        let mut bucket = boxes.swap_remove(best_idx);
        bucket.sort_unstable_by_key(|s| s.rgba[split_ch]);
        let half = total_count(&bucket) / 2;
        let mut acc = 0u64;
        let mut split_at = 1usize;
        for (i, s) in bucket.iter().enumerate() {
            acc += u64::from(s.count);
            if acc >= half {
                split_at = (i + 1).clamp(1, bucket.len() - 1);
                break;
            }
        }
        let right = bucket.split_off(split_at);
        boxes.push(bucket);
        boxes.push(right);
    }

    for b in boxes {
        palette.push(average_color(&b));
    }
    palette
}

fn total_count(samples: &[ColorSample]) -> u64 {
    samples.iter().map(|s| u64::from(s.count)).sum()
}

fn widest_channel(samples: &[ColorSample]) -> (usize, u8) {
    let mut min = [255u8; 4];
    let mut max = [0u8; 4];
    for s in samples {
        for c in 0..4 {
            min[c] = min[c].min(s.rgba[c]);
            max[c] = max[c].max(s.rgba[c]);
        }
    }
    let mut best_ch = 0;
    let mut best_range = 0;
    for c in 0..4 {
        let r = max[c] - min[c];
        if r > best_range {
            best_range = r;
            best_ch = c;
        }
    }
    (best_ch, best_range)
}

fn average_color(samples: &[ColorSample]) -> [u8; 4] {
    let mut sum = [0u64; 4];
    let mut total = 0u64;
    for s in samples {
        let w = u64::from(s.count);
        for c in 0..4 {
            sum[c] += u64::from(s.rgba[c]) * w;
        }
        total += w;
    }
    if total == 0 {
        return [0, 0, 0, 255];
    }
    [
        ((sum[0] + total / 2) / total) as u8,
        ((sum[1] + total / 2) / total) as u8,
        ((sum[2] + total / 2) / total) as u8,
        ((sum[3] + total / 2) / total) as u8,
    ]
}

/// 像素到调色板的最近邻映射 + 限幅 Floyd-Steinberg 抖动。
/// 全透明像素固定落到索引 0 且不向邻域传播误差；每行检查取消标志，并用 4096 槽直映缓存加速。
fn map_pixels_dithered(
    rgba: &[u8],
    width: usize,
    height: usize,
    palette: &[[u8; 4]],
    cancel_flag: Option<&AtomicBool>,
) -> Result<Vec<u8>, TranscodeError> {
    const CACHE_BITS: usize = 12;
    const CACHE_MASK: usize = (1 << CACHE_BITS) - 1;

    let mut indices = vec![0u8; width * height];
    let has_zero_alpha = palette.first().is_some_and(|p| p[3] == 0);
    let opaque_start = usize::from(has_zero_alpha && palette.len() > 1);
    // tag == 0 表示空槽（有效非透明像素 target[3] >= 1，u32::from_le_bytes 恒非 0）。
    let mut cache: Vec<(u32, u8)> = vec![(0, 0); CACHE_MASK + 1];

    // 双行误差缓冲（当前行 + 下一行），按 1/16 缩减误差强度避免高噪点反增压缩体积
    let mut cur_err = vec![[0i16; 4]; width + 2];
    let mut nxt_err = vec![[0i16; 4]; width + 2];

    for y in 0..height {
        if is_cancelled(cancel_flag) {
            return Err(TranscodeError::Cancelled);
        }
        cur_err.fill([0; 4]);
        std::mem::swap(&mut cur_err, &mut nxt_err);
        for x in 0..width {
            let off = (y * width + x) * 4;
            let a = rgba[off + 3];
            if a == 0 && has_zero_alpha {
                indices[y * width + x] = 0;
                continue;
            }
            let e = cur_err[x + 1];
            let target = [
                (i16::from(rgba[off]) + e[0]).clamp(0, 255) as u8,
                (i16::from(rgba[off + 1]) + e[1]).clamp(0, 255) as u8,
                (i16::from(rgba[off + 2]) + e[2]).clamp(0, 255) as u8,
                (i16::from(a) + e[3]).clamp(1, 255) as u8,
            ];
            let key = u32::from_le_bytes(target);
            let slot = ((key.wrapping_mul(0x9E37_79B1)) as usize >> (32 - CACHE_BITS)) & CACHE_MASK;
            let best_idx = if cache[slot].0 == key {
                usize::from(cache[slot].1)
            } else {
                let idx = nearest_palette_index(&target, palette, opaque_start);
                cache[slot] = (key, idx as u8);
                idx
            };
            indices[y * width + x] = best_idx as u8;
            let chosen = palette[best_idx];

            // 限幅误差并乘 0.75 阻尼，防止色块边缘出现雪花噪点
            let err = [
                ((i16::from(target[0]) - i16::from(chosen[0])) * 3 / 4).clamp(-48, 48),
                ((i16::from(target[1]) - i16::from(chosen[1])) * 3 / 4).clamp(-48, 48),
                ((i16::from(target[2]) - i16::from(chosen[2])) * 3 / 4).clamp(-48, 48),
                ((i16::from(target[3]) - i16::from(chosen[3])) * 3 / 4).clamp(-48, 48),
            ];
            for c in 0..4 {
                cur_err[x + 2][c] = cur_err[x + 2][c].saturating_add(err[c] * 7 / 16);
                nxt_err[x][c] = nxt_err[x][c].saturating_add(err[c] * 3 / 16);
                nxt_err[x + 1][c] = nxt_err[x + 1][c].saturating_add(err[c] * 5 / 16);
                nxt_err[x + 2][c] = nxt_err[x + 2][c].saturating_add(err[c] / 16);
            }
        }
    }
    Ok(indices)
}

fn nearest_palette_index(target: &[u8; 4], palette: &[[u8; 4]], start: usize) -> usize {
    let mut best_i = start;
    let mut best_d = u32::MAX;
    for (i, p) in palette.iter().enumerate().skip(start) {
        let dr = i32::from(target[0]) - i32::from(p[0]);
        let dg = i32::from(target[1]) - i32::from(p[1]);
        let db = i32::from(target[2]) - i32::from(p[2]);
        let da = i32::from(target[3]) - i32::from(p[3]);
        // 人眼亮度加权 + Alpha 权重
        let d = (dr * dr * 2 + dg * dg * 4 + db * db + da * da * 3) as u32;
        if d < best_d {
            best_d = d;
            best_i = i;
            if d == 0 {
                break;
            }
        }
    }
    best_i
}

/// 将调色板与索引图编码为 8-bit Indexed PNG（仅在含半透明/透明项时写 tRNS）。
fn encode_indexed_png(
    width: u32,
    height: u32,
    palette: &[[u8; 4]],
    indices: &[u8],
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::High);
        encoder.set_filter(png::Filter::NoFilter);

        let mut plte = Vec::with_capacity(palette.len() * 3);
        let mut trns = Vec::with_capacity(palette.len());
        let mut last_alpha = None;
        for (i, p) in palette.iter().enumerate() {
            plte.extend_from_slice(&p[..3]);
            trns.push(p[3]);
            if p[3] < 255 {
                last_alpha = Some(i);
            }
        }
        encoder.set_palette(plte);
        if let Some(last) = last_alpha {
            encoder.set_trns(&trns[..=last]);
        }
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(indices).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_noisy_rgba_png(w: u32, h: u32) -> Vec<u8> {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        let mut state: u32 = 0x1234_5678;
        for y in 0..h {
            for x in 0..w {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                if x < 16 && y < 16 {
                    // 左上角留全透明区块，验证透明不被污染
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
        crate::test_support::encode_rgba_png(w, h, &rgba)
    }

    #[test]
    fn skips_when_already_under_limit() {
        let src = make_noisy_rgba_png(32, 32);
        assert!(
            shrink_png_to_limit(&src, src.len() + 100, None, |b| b.to_vec())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn shrinks_oversized_png_and_preserves_dimensions_and_transparency() {
        let src = make_noisy_rgba_png(128, 128);
        assert!(src.len() > 30_000, "fixture should be large: {}", src.len());

        let limit = src.len() / 3;
        let shrunk = shrink_png_to_limit(&src, limit, None, |b| b.to_vec())
            .unwrap()
            .expect("oversized PNG must be quantized");
        assert!(
            shrunk.len() <= limit,
            "expected <= {limit}, got {}",
            shrunk.len()
        );

        let (w, h, rgba) = decode_rgba8(&shrunk).expect("output must be valid PNG");
        assert_eq!((w, h), (128, 128));
        // 左上角全透明像素必须保持 alpha == 0
        for y in 0..16usize {
            for x in 0..16usize {
                assert_eq!(rgba[(y * 128 + x) * 4 + 3], 0);
            }
        }
    }

    #[test]
    fn respects_cancel_flag_during_quantization() {
        let src = make_noisy_rgba_png(64, 64);
        let cancel = AtomicBool::new(true);
        let err = shrink_png_to_limit(&src, 1024, Some(&cancel), |b| b.to_vec()).unwrap_err();
        assert!(matches!(err, TranscodeError::Cancelled));
    }

    #[test]
    fn handles_invalid_zero_limit_transparent_semitransparent_and_rgb_inputs() {
        let noisy = make_noisy_rgba_png(32, 32);
        assert!(
            shrink_png_to_limit(&noisy, 0, None, |b| b.to_vec())
                .unwrap()
                .is_none()
        );
        assert!(
            shrink_png_to_limit(b"not a png", 10, None, |b| b.to_vec())
                .unwrap()
                .is_none()
        );

        // 全透明图：samples 为空，调色板只含透明槽 0，输出仍全透明
        let all_clear = vec![0u8; 32 * 32 * 4];
        let clear_pal = build_palette(&all_clear, 16);
        assert_eq!(clear_pal, vec![[0, 0, 0, 0]]);
        let clear_idx = map_pixels_dithered(&all_clear, 32, 32, &clear_pal, None).unwrap();
        let clear_png = encode_indexed_png(32, 32, &clear_pal, &clear_idx).unwrap();
        let (_, _, decoded_clear) = decode_rgba8(&clear_png).unwrap();
        assert!(decoded_clear.as_chunks::<4>().0.iter().all(|px| px[3] == 0));

        // 少色含半透明图（samples.len() <= budget）：保留半透明 alpha
        let mut semi = Vec::with_capacity(16 * 16 * 4);
        for x in 0..256 {
            if x % 2 == 0 {
                semi.extend_from_slice(&[200, 100, 50, 128]);
            } else {
                semi.extend_from_slice(&[20, 40, 220, 255]);
            }
        }
        let semi_pal = build_palette(&semi, 16);
        assert_eq!(semi_pal.len(), 2);
        let semi_idx = map_pixels_dithered(&semi, 16, 16, &semi_pal, None).unwrap();
        let semi_png = encode_indexed_png(16, 16, &semi_pal, &semi_idx).unwrap();
        let (_, _, decoded_semi) = decode_rgba8(&semi_png).unwrap();
        assert!(
            decoded_semi
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] == 128)
        );

        // 纯 RGB 源图（无透明）：encode_indexed_png 不应写入 tRNS chunk 且可被完整解码
        let mut rgb = Vec::with_capacity(64 * 64 * 3);
        let mut state: u32 = 0xCAFE_BABEu32;
        for _ in 0..(64 * 64) {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            rgb.extend_from_slice(&[
                ((state >> 24) & 0xFF) as u8,
                ((state >> 16) & 0xFF) as u8,
                ((state >> 8) & 0xFF) as u8,
            ]);
        }
        let mut rgb_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut rgb_png, 64, 64);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&rgb).unwrap();
        }
        let shrunk_rgb = shrink_png_to_limit(&rgb_png, rgb_png.len() / 2, None, |b| b.to_vec())
            .unwrap()
            .expect("oversized RGB PNG must quantize");
        assert!(
            !shrunk_rgb.windows(4).any(|w| w == b"tRNS"),
            "opaque RGB quantized PNG must not emit tRNS chunk"
        );
        let (rw, rh, decoded_rgb) = decode_rgba8(&shrunk_rgb).unwrap();
        assert_eq!((rw, rh), (64, 64));
        assert!(decoded_rgb.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
    }
}
