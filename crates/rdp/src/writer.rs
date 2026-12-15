//! 写出通道：会话循环与输入线程都只往队列里放已编码的帧，由一个写循环按顺序写进连接。
//!
//! 上行阻塞（发送缓冲满）因此不再挡住读包、解码与发布。所有帧进同一条队列，天然保序。

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use ironrdp_tokio::FramedWrite;
use tokio::sync::mpsc;

use crate::stats::SharedTiming;

/// 队列里的一帧。
pub(crate) enum Outbound {
    /// 一帧已编码好的字节；`origin` 是它从界面发出的那一刻（只有输入帧带）。
    Frame {
        bytes: Vec<u8>,
        origin: Option<Instant>,
    },
    /// 不再收帧：写完队列里剩下的就结束。
    Close,
}

/// 往队列里放帧的入口，会话线程与输入线程各持一份。
#[derive(Clone)]
pub struct WriteHandle {
    tx: mpsc::UnboundedSender<Outbound>,
    /// 关掉之后不再收帧：写循环收到 [`Outbound::Close`] 就收摊，排在其后的帧永远发不出去。
    closed: Arc<AtomicBool>,
}

impl WriteHandle {
    /// 放一帧。队列已经关掉（写循环结束）时返回 `false`，调用方据此知道连接没了。
    pub fn send(&self, bytes: Vec<u8>, origin: Option<Instant>) -> bool {
        !self.closed.load(Ordering::Relaxed)
            && self.tx.send(Outbound::Frame { bytes, origin }).is_ok()
    }

    /// 关掉队列：写循环把已入队的帧写完后结束。
    pub fn close(&self) -> bool {
        self.closed.store(true, Ordering::Relaxed);
        self.tx.send(Outbound::Close).is_ok()
    }
}

/// 一条写队列的两端。
pub(crate) struct WriteQueue {
    pub handle: WriteHandle,
    pub receiver: mpsc::UnboundedReceiver<Outbound>,
}

pub(crate) fn channel() -> WriteQueue {
    let (tx, receiver) = mpsc::unbounded_channel();
    WriteQueue {
        handle: WriteHandle {
            tx,
            closed: Arc::new(AtomicBool::new(false)),
        },
        receiver,
    }
}

/// 写循环：按入队顺序把帧写进连接。
///
/// 队列关掉时正常结束；写失败时带着错误结束，由会话循环在 `select!` 里那一支收走。
pub(crate) async fn run<W>(
    mut writer: W,
    mut receiver: mpsc::UnboundedReceiver<Outbound>,
    latency: Arc<SharedTiming>,
) -> Result<(), Box<dyn Error + Send + Sync>>
where
    W: FramedWrite,
{
    while let Some(outbound) = receiver.recv().await {
        let (bytes, origin) = match outbound {
            Outbound::Frame { bytes, origin } => (bytes, origin),
            Outbound::Close => return Ok(()),
        };
        writer.write_all(&bytes).await?;
        if let Some(origin) = origin {
            latency.record(origin.elapsed());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use ironrdp_tokio::FramedWrite;

    use super::*;
    use crate::stats::SharedTiming;

    /// 把写进来的字节原样记下来的假连接。
    #[derive(Clone)]
    struct Recorder(Arc<Mutex<Vec<u8>>>);

    impl FramedWrite for Recorder {
        type WriteAllFut<'write>
            = Pin<Box<dyn Future<Output = io::Result<()>> + 'write>>
        where
            Self: 'write;

        fn write_all<'a>(&'a mut self, buf: &'a [u8]) -> Self::WriteAllFut<'a> {
            let bytes = buf.to_vec();
            let sink = Arc::clone(&self.0);
            Box::pin(async move {
                sink.lock().expect("记录缓冲").extend_from_slice(&bytes);
                Ok(())
            })
        }
    }

    /// 第二次写入就报错的假连接。
    struct Failing(usize);

    impl FramedWrite for Failing {
        type WriteAllFut<'write>
            = Pin<Box<dyn Future<Output = io::Result<()>> + 'write>>
        where
            Self: 'write;

        fn write_all<'a>(&'a mut self, buf: &'a [u8]) -> Self::WriteAllFut<'a> {
            self.0 += 1;
            let failed = self.0 > 1;
            let _ = buf;
            Box::pin(async move {
                if failed {
                    Err(io::Error::other("线路断了"))
                } else {
                    Ok(())
                }
            })
        }
    }

    #[tokio::test]
    async fn frames_reach_the_stream_in_the_order_they_were_queued() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let queue = channel();
        let loop_fut = run(
            Recorder(Arc::clone(&written)),
            queue.receiver,
            Arc::new(SharedTiming::default()),
        );

        assert!(queue.handle.send(vec![1, 2], None));
        assert!(queue.handle.send(vec![3], None));
        assert!(queue.handle.close());

        loop_fut.await.expect("正常写完");
        assert_eq!(*written.lock().expect("记录缓冲"), vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn close_lets_the_loop_finish_after_draining() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let queue = channel();
        let loop_fut = run(
            Recorder(Arc::clone(&written)),
            queue.receiver,
            Arc::new(SharedTiming::default()),
        );

        assert!(queue.handle.send(vec![7], None));
        assert!(queue.handle.close());
        loop_fut.await.expect("关闭前入队的帧要写完");
        assert_eq!(*written.lock().expect("记录缓冲"), vec![7]);
    }

    #[tokio::test]
    async fn sending_after_close_is_refused() {
        let queue = channel();
        assert!(queue.handle.close());
        assert!(!queue.handle.send(vec![1], None), "队列关了就不再收帧");
    }

    #[tokio::test]
    async fn a_write_error_ends_the_loop_with_that_error() {
        let queue = channel();
        let loop_fut = run(
            Failing(0),
            queue.receiver,
            Arc::new(SharedTiming::default()),
        );

        assert!(queue.handle.send(vec![1], None));
        assert!(queue.handle.send(vec![2], None));
        let error = loop_fut.await.expect_err("第二次写入要报错");
        assert!(error.to_string().contains("线路断了"));
    }

    #[tokio::test]
    async fn an_input_frame_records_its_latency() {
        let latency = Arc::new(SharedTiming::default());
        let queue = channel();
        let loop_fut = run(
            Recorder(Arc::new(Mutex::new(Vec::new()))),
            queue.receiver,
            Arc::clone(&latency),
        );

        assert!(queue.handle.send(vec![1], Some(Instant::now())));
        assert!(queue.handle.send(vec![2], None));
        assert!(queue.handle.close());
        loop_fut.await.expect("正常写完");

        let timing = latency.take();
        assert!(timing.max_us > 0, "只有带起点的输入帧才计时");
        assert_eq!(
            latency.take(),
            crate::stats::Timing::default(),
            "结算后清空"
        );
    }
}
