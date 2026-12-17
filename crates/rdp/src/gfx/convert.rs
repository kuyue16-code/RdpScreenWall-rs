//! 码流格式与像素格式的转换。全部是纯函数，输入都当作不可信数据处理，绝不越界、绝不 panic。

use ironrdp_egfx::decode::Yuv420Frame;

/// Annex B 码流以起始码开头：三个或四个字节的 0 后跟一个 1。
pub(crate) fn looks_like_annex_b(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1])
}

/// 4 字节大端长度前缀的 AVC 码流 → Annex B。
///
/// 长度前缀说不通（越界、截断）时返回 `None`：宁可整帧丢掉，也不要把错位的数据喂给解码器。
pub(crate) fn avc_to_annex_b(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut rest = data;
    while !rest.is_empty() {
        let length = usize::try_from(u32::from_be_bytes(rest.get(..4)?.try_into().ok()?)).ok()?;
        let unit = rest.get(4..4 + length)?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
        rest = &rest[4 + length..];
    }
    Some(out)
}

/// NV12 → RGBA，按 MS-RDPEGFX 对 AVC420 的规定用 BT.709 全范围。
///
/// `stride` 是行距（字节）；`data` 的前 `stride × luma_rows` 字节是亮度平面，其后是
/// `stride × ⌈luma_rows / 2⌉` 字节的交错色度平面。缓冲比这还小时返回 `None`。
///
/// `luma_rows` 与 `height` 不必相等：显卡表面的亮度平面按宏块对齐（1080p 的表面是 1088 行），
/// 而 `height` 是 SPS 裁剪之后的可见高度。色度平面紧跟在整块亮度平面之后，拿可见高度去算它的
/// 偏移，会把色度读早好几行。
pub(crate) fn nv12_to_rgba(
    data: &[u8],
    stride: usize,
    width: usize,
    height: usize,
    luma_rows: usize,
) -> Option<Vec<u8>> {
    if luma_rows < height {
        return None;
    }
    let chroma_rows = luma_rows.div_ceil(2);
    let chroma_base = stride.checked_mul(luma_rows)?;
    let mut needed = chroma_base.checked_add(stride.checked_mul(chroma_rows)?)?;
    // 奇数宽度且行距正好等于宽度时，最后一行最后一个色度对要读到色度平面之外一格：
    // 缓冲没有这一格就整帧丢掉，绝不越界读。
    if width % 2 == 1 && stride == width {
        needed = needed.checked_add(1)?;
    }
    if data.len() < needed || stride < width {
        return None;
    }

    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let luma_row = y * stride;
        let chroma_row = chroma_base + (y / 2) * stride;
        for x in 0..width {
            let luma = i32::from(data[luma_row + x]);
            let chroma = chroma_row + (x / 2) * 2;
            let u = i32::from(data[chroma]) - 128;
            let v = i32::from(data[chroma + 1]) - 128;
            // 系数按 1/10000 定点：1.5748、0.1873、0.4681、1.8556。
            let red = luma + (15_748 * v) / 10_000;
            let green = luma - (1_873 * u) / 10_000 - (4_681 * v) / 10_000;
            let blue = luma + (18_556 * u) / 10_000;
            rgba.extend_from_slice(&[
                red.clamp(0, 255) as u8,
                green.clamp(0, 255) as u8,
                blue.clamp(0, 255) as u8,
                255,
            ]);
        }
    }
    Some(rgba)
}

/// NV12 → 紧凑的 Y/U/V 平面（AVC444 要 YUV 4:2:0 平面，由管线自己做颜色转换与 4:4:4 合成）。
///
/// 与 [`nv12_to_rgba`] 不同，这里不做逐像素换算：亮度逐行 `copy_from_slice`，
/// 色度按行拆 U/V 交错对（`chunks_exact(2)`）。1080p 一帧约 2MB 亮度 + 1MB 色度的纯拷贝，
/// 比先整块拷出 NV12 再逐像素换算省一遍内存往返——解码线程里每帧都跑，直接加在延迟上。
///
/// `width`/`height` 是可见尺寸，`luma_rows` 是按宏块对齐的亮度行数（≥ `height`）：
/// 色度平面紧跟在整块亮度平面之后，拿可见高度去算偏移会把色度读早。
pub(crate) fn nv12_to_planes(
    data: &[u8],
    stride: usize,
    width: usize,
    height: usize,
    luma_rows: usize,
) -> Option<Yuv420Frame> {
    if luma_rows < height || stride < width {
        return None;
    }
    let chroma_w = width.div_ceil(2);
    let chroma_h = height.div_ceil(2);
    let chroma_base = stride.checked_mul(luma_rows)?;
    let mut needed = chroma_base.checked_add(stride.checked_mul(luma_rows.div_ceil(2))?)?;
    // 奇数宽度且行距正好等于宽度时，最后一行最后一个色度对要读到色度平面之外一格：
    // 缓冲没有这一格就整帧丢掉，绝不越界读。
    if width % 2 == 1 && stride == width {
        needed = needed.checked_add(1)?;
    }
    if data.len() < needed {
        return None;
    }

    // 亮度：只抄可见宽度，行距按 `width` 紧凑排（丢掉行尾填充）。
    let mut y = vec![0u8; width.checked_mul(height)?];
    for row in 0..height {
        let from = row * stride;
        y[row * width..(row + 1) * width].copy_from_slice(data.get(from..from + width)?);
    }

    // 色度：NV12 里 U/V 交错，按行拆成各自紧凑的平面。
    let plane_len = chroma_w.checked_mul(chroma_h)?;
    let mut u = vec![0u8; plane_len];
    let mut v = vec![0u8; plane_len];
    for row in 0..chroma_h {
        let base = chroma_base + row * stride;
        let line = data.get(base..base + chroma_w * 2)?;
        let u_row = &mut u[row * chroma_w..(row + 1) * chroma_w];
        let v_row = &mut v[row * chroma_w..(row + 1) * chroma_w];
        for (out, pair) in u_row.iter_mut().zip(line.chunks_exact(2)) {
            *out = pair[0];
        }
        for (out, pair) in v_row.iter_mut().zip(line.chunks_exact(2)) {
            *out = pair[1];
        }
    }

    Yuv420Frame::new(
        u16::try_from(width).ok()?,
        u16::try_from(height).ok()?,
        y,
        width,
        u,
        v,
        chroma_w,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_splits_into_separate_yuv_planes() {
        // 2x2 NV12：亮度 10,20 / 30,40，一对色度 (U=90, V=240)。
        let nv12 = [10u8, 20, 30, 40, 90, 240];
        let frame = nv12_to_planes(&nv12, 2, 2, 2, 2).expect("合法的 NV12");
        assert_eq!((frame.width(), frame.height()), (2, 2));
        assert_eq!(frame.luma_row(0).expect("第 0 行"), &[10, 20]);
        assert_eq!(frame.luma_row(1).expect("第 1 行"), &[30, 40]);
        assert_eq!(frame.u_row(0).expect("U 第 0 行"), &[90]);
        assert_eq!(frame.v_row(0).expect("V 第 0 行"), &[240]);
    }

    #[test]
    fn a_truncated_nv12_yields_no_yuv_picture() {
        // 只有亮度平面、缺色度：整帧丢掉。
        assert!(nv12_to_planes(&[0u8; 4], 2, 2, 2, 2).is_none());
    }

    #[test]
    fn annex_b_is_recognised_by_its_start_code() {
        assert!(looks_like_annex_b(&[0, 0, 0, 1, 0x65]));
        assert!(looks_like_annex_b(&[0, 0, 1, 0x65]));
        assert!(!looks_like_annex_b(&[0, 0, 0, 2, 0x65, 0x88]));
    }

    #[test]
    fn length_prefixed_units_become_start_code_delimited_ones() {
        // 两个 NAL：长度 2 与 1。
        let avc = [0, 0, 0, 2, 0x67, 0x42, 0, 0, 0, 1, 0x68];
        assert_eq!(
            avc_to_annex_b(&avc).expect("合法的长度前缀"),
            vec![0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68]
        );
    }

    #[test]
    fn a_truncated_length_prefix_is_refused() {
        assert!(avc_to_annex_b(&[0, 0, 0, 4, 0x67]).is_none());
        assert!(avc_to_annex_b(&[0, 0]).is_none());
    }

    /// BT.709 全范围：亮度 128、色度都 128 是中性灰。
    #[test]
    fn neutral_chroma_gives_the_luma_as_grey() {
        let (width, height) = (2, 2);
        let nv12 = vec![128u8; width * height + width * height / 2];
        let rgba = nv12_to_rgba(&nv12, width, width, height, height).expect("缓冲够大");
        assert_eq!(rgba.len(), width * height * 4);
        for pixel in rgba.chunks_exact(4) {
            assert_eq!(pixel, [128, 128, 128, 255]);
        }
    }

    /// 行距比画面宽时，多出来的字节不能混进画面。
    #[test]
    fn a_stride_wider_than_the_picture_is_respected() {
        let (width, height, stride) = (2, 2, 4);
        let mut nv12 = vec![0u8; stride * height + stride * height / 2];
        for row in 0..height {
            for x in 0..width {
                nv12[row * stride + x] = 200;
            }
            // 行尾的填充字节故意写成别的值。
            nv12[row * stride + width] = 0;
        }
        let uv_base = stride * height;
        for row in 0..height / 2 {
            for x in 0..width {
                nv12[uv_base + row * stride + x] = 128;
            }
        }
        let rgba = nv12_to_rgba(&nv12, stride, width, height, height).expect("缓冲够大");
        for pixel in rgba.chunks_exact(4) {
            assert_eq!(pixel, [200, 200, 200, 255]);
        }
    }

    /// 缓冲比画面小的时候不能越界读：解码器给的尺寸不可信。
    #[test]
    fn a_buffer_smaller_than_the_picture_is_refused() {
        assert!(nv12_to_rgba(&[0u8; 4], 2, 2, 2, 2).is_none());
    }

    /// 奇数宽度、且行距正好等于宽度时，最后一个色度对要读到色度平面之外一格：
    /// 缓冲没有这一格就不能越界读，宁可整帧丢掉。
    #[test]
    fn an_odd_width_with_a_tight_stride_is_refused() {
        assert!(nv12_to_rgba(&[0u8; 9], 3, 3, 2, 2).is_none());
    }

    /// 色度平面接在整块亮度平面之后，而不是可见高度之后：显卡表面按宏块对齐，
    /// 可见高度只有 2 行时亮度平面照样占满 16 行。
    #[test]
    fn the_chroma_plane_starts_after_the_whole_luma_plane() {
        let (width, height, luma_rows, stride) = (2, 2, 16, 2);
        let mut nv12 = vec![0u8; stride * (luma_rows + luma_rows / 2)];
        for row in 0..height {
            for x in 0..width {
                nv12[row * stride + x] = 200;
            }
        }
        let chroma_base = stride * luma_rows;
        for row in 0..height.div_ceil(2) {
            for x in 0..width {
                nv12[chroma_base + row * stride + x] = 128;
            }
        }
        // 旧算法把色度平面放在可见高度之后：那里故意填成会染出颜色的值，
        // 认错了偏移的实现在这里就会露出颜色。
        for byte in &mut nv12[(stride * height)..(stride * height + width)] {
            *byte = 240;
        }
        let rgba = nv12_to_rgba(&nv12, stride, width, height, luma_rows).expect("缓冲够大");
        assert_eq!(rgba.len(), width * height * 4);
        for pixel in rgba.chunks_exact(4) {
            assert_eq!(pixel, [200, 200, 200, 255]);
        }
    }

    /// 缓冲撑不起整块对齐过的亮度平面时整帧丢掉：按可见高度算够用，按对齐后的高度算就不够。
    #[test]
    fn a_buffer_too_small_for_the_aligned_luma_plane_is_refused() {
        // 6 字节正好是 2 行亮度 + 1 行色度，但对齐到 16 行之后要 48 字节。
        assert!(nv12_to_rgba(&[0u8; 6], 2, 2, 2, 16).is_none());
    }

    /// 亮度平面比可见高度还矮的尺寸组合说不通，不能拿它去读。
    #[test]
    fn a_luma_plane_shorter_than_the_picture_is_refused() {
        assert!(nv12_to_rgba(&[0u8; 64], 2, 2, 4, 2).is_none());
    }

    /// 红色：亮度 63、色度 U=90、V=240（BT.709 全范围）。
    #[test]
    fn red_comes_out_red() {
        let (width, height) = (2, 2);
        let mut nv12 = vec![63u8; width * height];
        for _ in 0..(width * height / 4) {
            nv12.push(90);
            nv12.push(240);
        }
        let rgba = nv12_to_rgba(&nv12, width, width, height, height).expect("缓冲够大");
        let pixel = &rgba[..4];
        // 这一组输入按 BT.709 全范围算出来的红正好是 239（63 + 1.5748 × 112 = 239.38）：
        // 阈值取 235，容得下定点取整的那点误差，又照样能认出「红就是红」。
        assert!(
            pixel[0] > 235 && pixel[1] < 20 && pixel[2] < 20,
            "{pixel:?}"
        );
        assert_eq!(pixel[3], 255);
    }
}
