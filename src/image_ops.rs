use crate::detector::FaceBox;
use crate::framer::CropRect;
use anyhow::{anyhow, Context, Result};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

pub fn decode_mjpg_to_rgb(mjpg: &[u8]) -> Result<(Vec<u8>, u32, u32)> {
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(mjpg), options);
    let pixels = decoder.decode().map_err(|e| anyhow!("JPEG decode error: {e:?}"))?;
    let info = decoder
        .info()
        .context("Missing JPEG dimensions after decode")?;
    Ok((pixels, info.width as u32, info.height as u32))
}

#[inline]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

pub fn decode_yuyv_to_rgb(yuyv: &[u8], width: u32, height: u32, out: &mut Vec<u8>) {
    let expected_rgb = (width * height * 3) as usize;
    out.resize(expected_rgb, 0);
    let pairs = (width * height / 2) as usize;
    for i in 0..pairs {
        let s = i * 4;
        if s + 3 >= yuyv.len() {
            break;
        }
        let y0 = yuyv[s] as i32;
        let u = yuyv[s + 1] as i32 - 128;
        let y1 = yuyv[s + 2] as i32;
        let v = yuyv[s + 3] as i32 - 128;

        let d = i * 6;
        let c0 = y0 - 16;
        let c1 = y1 - 16;

        out[d] = clamp_u8((298 * c0 + 409 * v + 128) >> 8);
        out[d + 1] = clamp_u8((298 * c0 - 100 * u - 208 * v + 128) >> 8);
        out[d + 2] = clamp_u8((298 * c0 + 516 * u + 128) >> 8);

        out[d + 3] = clamp_u8((298 * c1 + 409 * v + 128) >> 8);
        out[d + 4] = clamp_u8((298 * c1 - 100 * u - 208 * v + 128) >> 8);
        out[d + 5] = clamp_u8((298 * c1 + 516 * u + 128) >> 8);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn crop_and_resize_rgb(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    crop: CropRect,
    dst_w: u32,
    dst_h: u32,
    mirror: bool,
    resizer: &mut Resizer,
    dst: &mut Vec<u8>,
) -> Result<()> {
    let dst_len = (dst_w * dst_h * 3) as usize;
    dst.resize(dst_len, 0);

    let src_img = ImageRef::new(src_w, src_h, src, PixelType::U8x3)
        .context("Invalid source RGB image for resize")?;

    let mut dst_buf = Image::from_slice_u8(dst_w, dst_h, dst.as_mut_slice(), PixelType::U8x3)
        .context("Invalid destination RGB image for resize")?;

    let left = (crop.x as f64 * src_w as f64).clamp(0.0, (src_w.saturating_sub(1)) as f64);
    let top = (crop.y as f64 * src_h as f64).clamp(0.0, (src_h.saturating_sub(1)) as f64);
    let width = (crop.w as f64 * src_w as f64).clamp(1.0, src_w as f64 - left);
    let height = (crop.h as f64 * src_h as f64).clamp(1.0, src_h as f64 - top);

    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
        .crop(left, top, width, height);

    resizer
        .resize(&src_img, &mut dst_buf, &options)
        .context("Failed to crop and resize RGB frame")?;

    if mirror {
        flip_horizontal_rgb(dst, dst_w, dst_h);
    }
    Ok(())
}

pub fn flip_horizontal_rgb(rgb: &mut [u8], width: u32, height: u32) {
    let w = width as usize;
    let row_bytes = w * 3;
    for y in 0..height as usize {
        let row = &mut rgb[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..w / 2 {
            let l = x * 3;
            let r = (w - 1 - x) * 3;
            row.swap(l, r);
            row.swap(l + 1, r + 1);
            row.swap(l + 2, r + 2);
        }
    }
}

pub fn rgb_to_yuyv(rgb: &[u8], width: u32, height: u32, yuyv_out: &mut Vec<u8>) {
    let out_len = (width * height * 2) as usize;
    yuyv_out.resize(out_len, 0);
    let pairs = (width * height / 2) as usize;

    for i in 0..pairs {
        let s = i * 6;
        let d = i * 4;
        if s + 5 >= rgb.len() {
            break;
        }
        let r0 = rgb[s] as i32;
        let g0 = rgb[s + 1] as i32;
        let b0 = rgb[s + 2] as i32;
        let r1 = rgb[s + 3] as i32;
        let g1 = rgb[s + 4] as i32;
        let b1 = rgb[s + 5] as i32;

        // Standard BT.601 studio-swing integer conversion.
        let y0 = ((66 * r0 + 129 * g0 + 25 * b0 + 128) >> 8) + 16;
        let y1 = ((66 * r1 + 129 * g1 + 25 * b1 + 128) >> 8) + 16;

        let ra = (r0 + r1) >> 1;
        let ga = (g0 + g1) >> 1;
        let ba = (b0 + b1) >> 1;
        let u = ((-38 * ra - 74 * ga + 112 * ba + 128) >> 8) + 128;
        let v = ((112 * ra - 94 * ga - 18 * ba + 128) >> 8) + 128;

        yuyv_out[d] = clamp_u8(y0);
        yuyv_out[d + 1] = clamp_u8(u);
        yuyv_out[d + 2] = clamp_u8(y1);
        yuyv_out[d + 3] = clamp_u8(v);
    }
}

pub fn compute_roi_sharpness_rgb(rgb: &[u8], width: u32, height: u32, roi: CropRect) -> f64 {
    if width < 6 || height < 6 || rgb.len() < (width * height * 3) as usize {
        return 0.0;
    }
    let w = width as usize;
    let h = height as usize;
    let x1 = (roi.x.clamp(0.0, 1.0) * w as f32).floor() as usize;
    let y1 = (roi.y.clamp(0.0, 1.0) * h as f32).floor() as usize;
    let x2 = ((roi.x + roi.w).clamp(0.0, 1.0) * w as f32).ceil() as usize;
    let y2 = ((roi.y + roi.h).clamp(0.0, 1.0) * h as f32).ceil() as usize;

    let roi_w = x2.min(w).saturating_sub(x1);
    let roi_h = y2.min(h).saturating_sub(y1);
    if roi_w < 6 || roi_h < 6 {
        return 0.0;
    }

    let step = if roi_w > 200 || roi_h > 200 { 2 } else { 1 };
    let x_start = (x1 + step).min(w.saturating_sub(step + 1));
    let y_start = (y1 + step).min(h.saturating_sub(step + 1));
    let x_end = x2.min(w).saturating_sub(step);
    let y_end = y2.min(h).saturating_sub(step);
    if x_end <= x_start || y_end <= y_start {
        return 0.0;
    }

    let luma = |px: usize, py: usize| -> i32 {
        let idx = (py * w + px) * 3;
        (77 * rgb[idx] as i32 + 150 * rgb[idx + 1] as i32 + 29 * rgb[idx + 2] as i32) >> 8
    };

    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut count = 0u64;

    let mut y = y_start;
    while y < y_end {
        let mut x = x_start;
        while x < x_end {
            let lap = (4 * luma(x, y)
                - luma(x - step, y)
                - luma(x + step, y)
                - luma(x, y - step)
                - luma(x, y + step)) as f64;
            sum += lap;
            sum_sq += lap * lap;
            count += 1;
            x += step;
        }
        y += step;
    }

    if count == 0 {
        return 0.0;
    }
    let mean = sum / count as f64;
    (sum_sq / count as f64 - mean * mean).max(0.0)
}

pub fn draw_overlay_rgb(
    rgb: &mut [u8],
    width: u32,
    height: u32,
    faces: &[FaceBox],
    crop: CropRect,
) {
    // Draw detected face boxes in cyan.
    for f in faces {
        draw_rect(
            rgb,
            width,
            height,
            f.x1,
            f.y1,
            f.x2,
            f.y2,
            [56, 189, 248],
            2,
        );
    }
    // Draw active crop viewport in emerald green.
    draw_rect(
        rgb,
        width,
        height,
        crop.x,
        crop.y,
        crop.x + crop.w,
        crop.y + crop.h,
        [52, 211, 153],
        3,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_rect(
    rgb: &mut [u8],
    width: u32,
    height: u32,
    x1_n: f32,
    y1_n: f32,
    x2_n: f32,
    y2_n: f32,
    color: [u8; 3],
    thickness: u32,
) {
    if width == 0 || height == 0 {
        return;
    }
    let w = width as i32;
    let h = height as i32;
    let x1 = (x1_n * w as f32).round().clamp(0.0, (w - 1) as f32) as i32;
    let y1 = (y1_n * h as f32).round().clamp(0.0, (h - 1) as f32) as i32;
    let x2 = (x2_n * w as f32).round().clamp(0.0, (w - 1) as f32) as i32;
    let y2 = (y2_n * h as f32).round().clamp(0.0, (h - 1) as f32) as i32;
    if x2 <= x1 || y2 <= y1 {
        return;
    }

    let t = thickness as i32;
    let mut set_px = |px: i32, py: i32| {
        if px >= 0 && px < w && py >= 0 && py < h {
            let idx = ((py * w + px) * 3) as usize;
            if idx + 2 < rgb.len() {
                rgb[idx] = color[0];
                rgb[idx + 1] = color[1];
                rgb[idx + 2] = color[2];
            }
        }
    };

    for dy in 0..t {
        for px in x1..=x2 {
            set_px(px, y1 + dy);
            set_px(px, y2 - dy);
        }
    }
    for dx in 0..t {
        for py in y1..=y2 {
            set_px(x1 + dx, py);
            set_px(x2 - dx, py);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_resize_and_mirror_work() {
        // 4x2 image: left half red, right half blue.
        let mut src = Vec::new();
        for _y in 0..2 {
            src.extend_from_slice(&[255, 0, 0, 255, 0, 0, 0, 0, 255, 0, 0, 255]);
        }
        let mut resizer = Resizer::new();
        let mut dst = Vec::new();
        crop_and_resize_rgb(
            &src,
            4,
            2,
            CropRect::default(),
            4,
            2,
            true,
            &mut resizer,
            &mut dst,
        )
        .expect("resize");
        assert_eq!(dst.len(), 4 * 2 * 3);
        // After mirror, left pixel should be blue, right pixel red.
        assert!(dst[2] > 200 && dst[0] < 50);
        assert!(dst[9] > 200 && dst[11] < 50);
    }

    #[test]
    fn rgb_to_yuyv_black_and_white() {
        let mut yuyv = Vec::new();
        let black = vec![0u8; 4 * 2 * 3];
        rgb_to_yuyv(&black, 4, 2, &mut yuyv);
        assert_eq!(yuyv.len(), 4 * 2 * 2);
        assert_eq!(yuyv[0], 16);
        assert_eq!(yuyv[1], 128);
        assert_eq!(yuyv[2], 16);
        assert_eq!(yuyv[3], 128);

        let white = vec![255u8; 4 * 2 * 3];
        rgb_to_yuyv(&white, 4, 2, &mut yuyv);
        assert_eq!(yuyv[0], 235);
        assert_eq!(yuyv[1], 128);
        assert_eq!(yuyv[2], 235);
        assert_eq!(yuyv[3], 128);
    }

    #[test]
    fn roi_sharpness_distinguishes_sharp_from_flat_and_blurry() {
        let w = 64u32;
        let h = 64u32;
        let roi = CropRect::default();

        // Flat image -> 0 sharpness.
        let flat = vec![128u8; (w * h * 3) as usize];
        let s_flat = compute_roi_sharpness_rgb(&flat, w, h, roi);
        assert!(s_flat < 1e-6, "s_flat={s_flat}");

        // Sharp checkerboard pattern.
        let mut sharp = vec![0u8; (w * h * 3) as usize];
        for y in 0..h {
            for x in 0..w {
                let v = if ((x / 4) + (y / 4)) % 2 == 0 { 240 } else { 15 };
                let idx = ((y * w + x) * 3) as usize;
                sharp[idx] = v;
                sharp[idx + 1] = v;
                sharp[idx + 2] = v;
            }
        }
        // Box-blurred version of the checkerboard.
        let mut blurry = sharp.clone();
        for y in 1..(h - 1) {
            for x in 1..(w - 1) {
                let mut acc = 0u32;
                for dy in -1i32..=1 {
                    for dx in -1i32..=1 {
                        let px = (x as i32 + dx) as u32;
                        let py = (y as i32 + dy) as u32;
                        acc += sharp[((py * w + px) * 3) as usize] as u32;
                    }
                }
                let avg = (acc / 9) as u8;
                let idx = ((y * w + x) * 3) as usize;
                blurry[idx] = avg;
                blurry[idx + 1] = avg;
                blurry[idx + 2] = avg;
            }
        }

        let s_sharp = compute_roi_sharpness_rgb(&sharp, w, h, roi);
        let s_blurry = compute_roi_sharpness_rgb(&blurry, w, h, roi);
        assert!(s_sharp > s_blurry * 1.5, "sharp={s_sharp} blurry={s_blurry}");
        assert!(s_blurry > s_flat + 10.0, "blurry={s_blurry} flat={s_flat}");
    }

    #[test]
    fn draw_overlay_handles_out_of_bounds_safely() {
        let mut rgb = vec![0u8; 32 * 24 * 3];
        let faces = [FaceBox {
            x1: -0.5,
            y1: -0.2,
            x2: 1.5,
            y2: 1.2,
            score: 0.9,
        }];
        let crop = CropRect {
            x: 0.1,
            y: 0.1,
            w: 0.8,
            h: 0.8,
        };
        draw_overlay_rgb(&mut rgb, 32, 24, &faces, crop);
        assert!(rgb.iter().any(|&v| v > 0));
    }
}
