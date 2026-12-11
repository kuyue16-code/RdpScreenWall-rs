//! 会话帧缓冲。
//!
//! IronRDP 把图形更新直接解码进它自己的 `DecodedImage`，不对外报告脏矩形，
//! 因此这里按整帧快照交给 UI：会话任务拷贝一份 RGBA，UI 拿去更新纹理。
//! 只传「最新一帧」，UI 跟不上时旧帧会被覆盖，会话任务不会因为 UI 而堆积。

/// 一帧远程画面：RGBA32，按行紧密排列。
#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u8>,
    /// 从会话启动开始递增的帧号，UI 用它判断有没有新画面。
    pub seq: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    SizeMismatch {
        width: u16,
        height: u16,
        expected: usize,
        actual: usize,
    },
}

/// 状态栏要直接显示这句话，所以是中文句子而不是 Debug 结构体。
impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::SizeMismatch {
                width,
                height,
                expected,
                actual,
            } => write!(
                f,
                "像素长度不符：期望 {expected} 字节，实际 {actual} 字节（画面 {width}×{height}）"
            ),
        }
    }
}

/// 会话任务侧的可写帧缓冲。
#[derive(Debug)]
pub struct FrameBuffer {
    width: u16,
    height: u16,
    seq: u64,
    current: Option<std::sync::Arc<Frame>>,
}

impl FrameBuffer {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            seq: 0,
            current: None,
        }
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// 用解码后的整帧替换当前帧。分辨率变化（动态分辨率）时按新尺寸重建。
    pub fn replace(&mut self, width: u16, height: u16, rgba: &[u8]) -> Result<(), FrameError> {
        let expected = usize::from(width) * usize::from(height) * 4;
        if rgba.len() != expected {
            return Err(FrameError::SizeMismatch {
                width,
                height,
                expected,
                actual: rgba.len(),
            });
        }

        self.seq += 1;
        self.width = width;
        self.height = height;
        self.current = Some(std::sync::Arc::new(Frame {
            width,
            height,
            pixels: rgba.to_vec(),
            seq: self.seq,
        }));
        Ok(())
    }

    /// 已发出的快照不会被后续写入改动：每帧一个 `Arc`，UI 拿到的是引用。
    pub fn snapshot(&self) -> Option<std::sync::Arc<Frame>> {
        self.current.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u16, height: u16, v: u8) -> Vec<u8> {
        vec![v; width as usize * height as usize * 4]
    }

    #[test]
    fn new_buffer_matches_desktop_size_and_has_no_frame_yet() {
        let buf = FrameBuffer::new(4, 2);
        assert_eq!(buf.width(), 4);
        assert_eq!(buf.height(), 2);
        assert_eq!(buf.seq(), 0, "还没收到画面时帧号应为 0");
        assert!(buf.snapshot().is_none(), "没有画面时不应发出快照");
    }

    #[test]
    fn replace_copies_pixels_and_advances_sequence() {
        let mut buf = FrameBuffer::new(2, 1);
        buf.replace(2, 1, &solid(2, 1, 0xAB)).expect("写入合法帧");

        let frame = buf.snapshot().expect("写入后应有快照");
        assert_eq!(frame.seq, 1);
        assert_eq!(frame.width, 2);
        assert_eq!(frame.height, 1);
        assert_eq!(frame.pixels.len(), 8);
        assert!(frame.pixels.iter().all(|&b| b == 0xAB));
    }

    #[test]
    fn replace_with_wrong_length_is_rejected_and_keeps_previous_frame() {
        let mut buf = FrameBuffer::new(2, 1);
        buf.replace(2, 1, &solid(2, 1, 0x11)).expect("写入合法帧");

        let err = buf.replace(2, 1, &solid(3, 1, 0x22)).unwrap_err();
        assert!(
            matches!(
                err,
                FrameError::SizeMismatch {
                    expected: 8,
                    actual: 12,
                    ..
                }
            ),
            "应报长度不符，实际：{err}"
        );

        let frame = buf.snapshot().expect("出错后仍是上一帧");
        assert_eq!(frame.seq, 1, "失败的写入不应该推进帧号");
        assert!(frame.pixels.iter().all(|&b| b == 0x11));
    }

    #[test]
    fn resolution_change_reallocates_buffer() {
        let mut buf = FrameBuffer::new(2, 1);
        buf.replace(2, 1, &solid(2, 1, 0x11)).expect("写入合法帧");
        buf.replace(4, 2, &solid(4, 2, 0x33))
            .expect("动态分辨率变更后应能写入新尺寸");

        assert_eq!(buf.width(), 4);
        assert_eq!(buf.height(), 2);
        let frame = buf.snapshot().expect("写入后应有快照");
        assert_eq!(frame.pixels.len(), 32);
        assert!(frame.pixels.iter().all(|&b| b == 0x33));
    }

    #[test]
    fn snapshot_is_not_changed_by_later_writes() {
        let mut buf = FrameBuffer::new(1, 1);
        buf.replace(1, 1, &solid(1, 1, 0x11)).expect("写入合法帧");
        let old = buf.snapshot().expect("写入后应有快照");

        buf.replace(1, 1, &solid(1, 1, 0x22)).expect("写入第二帧");
        let new = buf.snapshot().expect("应有第二帧");

        assert_eq!(old.seq, 1);
        assert_eq!(new.seq, 2);
        assert_eq!(old.pixels, vec![0x11; 4], "已发出的快照不能被后续写入改变");
        assert_eq!(new.pixels, vec![0x22; 4]);
    }
}
