//! 写出通道：会话循环与输入线程都只往队列里放已编码的帧，由一个写循环按顺序写进连接。
//!
//! 上行阻塞（发送缓冲满）因此不再挡住读包、解码与发布。所有帧进同一条队列，天然保序。

use std::error::Error;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use ironrdp_tokio::FramedWrite;
use tokio::sync::mpsc;

use crate::stats::SharedTiming;

/// 队列里还没写出的帧数：入队加一，写循环收到一帧减一。
///
/// 只用于日志——规格（§8）要求把队列长度纳入 `debug` 日志，积压说明上行线路慢。计数不设上限：
/// 要丢帧就得决定丢谁，那是行为变更。
pub type Backlog = Arc<AtomicUsize>;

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
    /// 「已经关掉」标记，和入队共用这一把锁。
    ///
    /// 先看标记再入队若不是原子的，另一份句柄的 [`WriteHandle::close`] 能把 `Close` 插在这一帧
    /// 前面——写循环收到 `Close` 就收摊，这一帧被静默丢掉，而 `send` 已经返回了 `true`。
    closed: Arc<Mutex<bool>>,
    /// 还没写出的帧数；写循环那一头也拿同一份。
    backlog: Backlog,
}

impl WriteHandle {
    /// 放一帧。队列已经关掉（写循环结束）时返回 `false`，调用方据此知道连接没了。
    ///
    /// 返回 `true` 的帧一定写得出去：看标记与入队在同一个临界区里，帧不可能排在 `Close` 后面。
    pub fn send(&self, bytes: Vec<u8>, origin: Option<Instant>) -> bool {
        let closed = self.lock();
        if *closed {
            return false;
        }
        // 先加后送：写循环可能在 `send` 返回之前就把这一帧取走并减一，反过来会减成负数。
        self.backlog.fetch_add(1, Ordering::Relaxed);
        if self.tx.send(Outbound::Frame { bytes, origin }).is_ok() {
            true
        } else {
            self.backlog.fetch_sub(1, Ordering::Relaxed);
            false
        }
    }

    /// 关掉队列：写循环把已入队的帧写完后结束。
    pub fn close(&self) -> bool {
        let mut closed = self.lock();
        *closed = true;
        self.tx.send(Outbound::Close).is_ok()
    }

    /// 队列里还没写出的帧数。
    pub fn backlog(&self) -> usize {
        self.backlog.load(Ordering::Relaxed)
    }

    fn lock(&self) -> MutexGuard<'_, bool> {
        // 锁里只有置位与入队，没有会 panic 的东西；被毒化了也照常工作。
        self.closed.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// 一条写队列的两端。
pub(crate) struct WriteQueue {
    pub handle: WriteHandle,
    pub receiver: mpsc::UnboundedReceiver<Outbound>,
    /// 与 `handle` 共用的那份积压计数，写循环要拿它减一。
    pub backlog: Backlog,
}

pub(crate) fn channel() -> WriteQueue {
    let (tx, receiver) = mpsc::unbounded_channel();
    let backlog: Backlog = Arc::new(AtomicUsize::new(0));
    WriteQueue {
        handle: WriteHandle {
            tx,
            closed: Arc::new(Mutex::new(false)),
            backlog: Arc::clone(&backlog),
        },
        receiver,
        backlog,
    }
}

/// 写循环：按入队顺序把帧写进连接。
///
/// 会话把它起成独立任务：会话任务停在任何一处（重新激活的锁步握手尤其如此）时运行时都会轮询
/// 它。队列关掉时正常结束；写失败时带着错误结束，由会话循环在 `select!` 里那一支收走。
pub(crate) async fn run<W>(
    mut writer: W,
    mut receiver: mpsc::UnboundedReceiver<Outbound>,
    latency: Arc<SharedTiming>,
    backlog: Backlog,
) -> Result<(), Box<dyn Error + Send + Sync>>
where
    W: FramedWrite,
{
    let outcome = write_queued(&mut writer, &mut receiver, &latency, &backlog).await;
    // 写循环结束：队列里剩下的帧不会再写出去（接收端随函数结束一起丢掉），计数归零——
    // 留着的话日志里的积压只涨不落，看着像还有东西在排队。
    backlog.store(0, Ordering::Relaxed);
    outcome
}

async fn write_queued<W>(
    writer: &mut W,
    receiver: &mut mpsc::UnboundedReceiver<Outbound>,
    latency: &SharedTiming,
    backlog: &AtomicUsize,
) -> Result<(), Box<dyn Error + Send + Sync>>
where
    W: FramedWrite,
{
    while let Some(outbound) = receiver.recv().await {
        let (bytes, origin) = match outbound {
            Outbound::Frame { bytes, origin } => {
                backlog.fetch_sub(1, Ordering::Relaxed);
                (bytes, origin)
            }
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
    use std::sync::{Arc, Barrier, Mutex};
    use std::time::{Duration, Instant};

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

    /// 每次写入都先睡一觉的假连接：让「从入队到写完」的耗时确定性地超过 1 微秒，计时断言因此
    /// 不依赖机器快慢（`Instant::elapsed` 快起来会被截断成 0）。
    struct Slow(Arc<Mutex<Vec<u8>>>);

    impl FramedWrite for Slow {
        type WriteAllFut<'write>
            = Pin<Box<dyn Future<Output = io::Result<()>> + 'write>>
        where
            Self: 'write;

        fn write_all<'a>(&'a mut self, buf: &'a [u8]) -> Self::WriteAllFut<'a> {
            let bytes = buf.to_vec();
            let sink = Arc::clone(&self.0);
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(2)).await;
                sink.lock().expect("记录缓冲").extend_from_slice(&bytes);
                Ok(())
            })
        }
    }

    /// 写出来的 future 是 `Send` 的假连接：只有这样 `run` 才能像会话里那样起成独立任务。
    struct SendRecorder(Arc<Mutex<Vec<u8>>>);

    impl FramedWrite for SendRecorder {
        type WriteAllFut<'write>
            = Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'write>>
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

    /// 写之前先报告一声、等到放行才写完的假连接：用来把「写循环已经取走第几帧」钉死。
    struct Gated {
        entered: mpsc::UnboundedSender<()>,
        released: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<()>>>,
        written: Arc<Mutex<Vec<u8>>>,
    }

    impl FramedWrite for Gated {
        type WriteAllFut<'write>
            = Pin<Box<dyn Future<Output = io::Result<()>> + 'write>>
        where
            Self: 'write;

        fn write_all<'a>(&'a mut self, buf: &'a [u8]) -> Self::WriteAllFut<'a> {
            let bytes = buf.to_vec();
            let entered = self.entered.clone();
            let released = Arc::clone(&self.released);
            let written = Arc::clone(&self.written);
            Box::pin(async move {
                let _ = entered.send(());
                // 用 tokio 的锁：标准库的锁守卫不能跨 await 拿着。
                released.lock().await.recv().await;
                written.lock().expect("记录缓冲").extend_from_slice(&bytes);
                Ok(())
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
            Arc::clone(&queue.backlog),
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
            Arc::clone(&queue.backlog),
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

    /// 被拒绝的入队不计入积压：计数只描述「还在队列里的帧」。
    #[test]
    fn a_refused_send_does_not_count_towards_the_backlog() {
        let queue = channel();
        assert!(queue.handle.close());
        assert!(!queue.handle.send(vec![1], None));
        assert_eq!(queue.handle.backlog(), 0, "没进队列的帧不算积压");
    }

    /// 积压随写循环取走帧而回落，写完后归零。
    ///
    /// 用一道门把写循环钉在第一帧上：它已经取走一帧、还没写完，这时队列里正好还剩两帧。
    #[tokio::test]
    async fn the_backlog_falls_back_as_the_loop_takes_the_frames() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
        let (released_tx, released_rx) = mpsc::unbounded_channel();
        let queue = channel();
        let backlog = Arc::clone(&queue.backlog);
        let loop_fut = run(
            Gated {
                entered: entered_tx,
                released: Arc::new(tokio::sync::Mutex::new(released_rx)),
                written: Arc::clone(&written),
            },
            queue.receiver,
            Arc::new(SharedTiming::default()),
            Arc::clone(&backlog),
        );

        assert!(queue.handle.send(vec![1], None));
        assert!(queue.handle.send(vec![2], None));
        assert!(queue.handle.send(vec![3], None));
        assert_eq!(queue.handle.backlog(), 3, "三帧都还没写出");
        assert!(queue.handle.close());
        assert_eq!(queue.handle.backlog(), 3, "关闭信号不是帧，不计入");

        let driver = async {
            entered_rx.recv().await.expect("写循环开始写第一帧");
            assert_eq!(backlog.load(Ordering::Relaxed), 2, "取走一帧就减一");
            // 三帧各要一次放行（第一帧正卡在这一道门上）。
            for _ in 0..3 {
                released_tx.send(()).expect("放行");
            }
        };
        let (outcome, ()) = tokio::join!(loop_fut, driver);
        outcome.expect("正常写完");

        assert_eq!(backlog.load(Ordering::Relaxed), 0, "写完后不留积压");
        assert_eq!(*written.lock().expect("记录缓冲"), vec![1, 2, 3]);
    }

    /// 写失败后写循环结束：队列里剩下的帧不会再写出去，计数不能留下一个只涨不落的假象。
    #[tokio::test]
    async fn a_failed_write_leaves_no_backlog_behind() {
        let queue = channel();
        let backlog = Arc::clone(&queue.backlog);
        let loop_fut = run(
            Failing(0),
            queue.receiver,
            Arc::new(SharedTiming::default()),
            Arc::clone(&backlog),
        );

        assert!(queue.handle.send(vec![1], None));
        assert!(queue.handle.send(vec![2], None));
        assert!(queue.handle.send(vec![3], None));
        assert_eq!(backlog.load(Ordering::Relaxed), 3);

        let error = loop_fut.await.expect_err("第二次写入要报错");
        assert!(error.to_string().contains("线路断了"));
        assert_eq!(
            backlog.load(Ordering::Relaxed),
            0,
            "写循环结束后不再有等待写出的帧"
        );
    }

    #[tokio::test]
    async fn a_write_error_ends_the_loop_with_that_error() {
        let queue = channel();
        let loop_fut = run(
            Failing(0),
            queue.receiver,
            Arc::new(SharedTiming::default()),
            Arc::clone(&queue.backlog),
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
            Slow(Arc::new(Mutex::new(Vec::new()))),
            queue.receiver,
            Arc::clone(&latency),
            Arc::clone(&queue.backlog),
        );

        assert!(queue.handle.send(vec![1], Some(Instant::now())));
        assert!(queue.handle.send(vec![2], None));
        assert!(queue.handle.close());
        loop_fut.await.expect("正常写完");

        // 写入本身固定睡 2ms，所以至少记下 2000 微秒：断言不靠「写得多快」。
        let timing = latency.take();
        assert!(
            timing.max_us >= 2_000,
            "带起点的输入帧要计时，实测 {} 微秒",
            timing.max_us
        );
        assert_eq!(
            latency.take(),
            crate::stats::Timing::default(),
            "结算后清空"
        );
    }

    /// 不带起点的帧（响应帧、帧确认）不该进输入耗时那一格。
    #[tokio::test]
    async fn a_frame_without_an_origin_is_not_timed() {
        let latency = Arc::new(SharedTiming::default());
        let queue = channel();
        let loop_fut = run(
            Slow(Arc::new(Mutex::new(Vec::new()))),
            queue.receiver,
            Arc::clone(&latency),
            Arc::clone(&queue.backlog),
        );

        assert!(queue.handle.send(vec![1], None));
        assert!(queue.handle.send(vec![2], None));
        assert!(queue.handle.close());
        loop_fut.await.expect("正常写完");

        assert_eq!(
            latency.take(),
            crate::stats::Timing::default(),
            "没有起点的帧不计时"
        );
    }

    /// 写循环起成独立任务之后，会话任务停在别处时它照样把帧写出去。
    ///
    /// 重新激活是锁步协议：服务端要先收到我们的响应才发下一条激活 PDU。写循环若只在会话循环的
    /// `select!` 与收尾两处被轮询，会话停在读下一条上时握手响应就一直躺在队列里，会话永久卡死。
    #[tokio::test]
    async fn a_spawned_write_loop_keeps_writing_while_the_caller_is_parked_elsewhere() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let queue = channel();
        let handle = queue.handle.clone();
        let task = tokio::task::spawn(run(
            SendRecorder(Arc::clone(&written)),
            queue.receiver,
            Arc::new(SharedTiming::default()),
            Arc::clone(&queue.backlog),
        ));

        assert!(handle.send(vec![1, 2], None));
        // 模拟重新激活里等下一条服务端 PDU：主任务停在这里，期间没有任何人去轮询写循环。
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            *written.lock().expect("记录缓冲"),
            vec![1, 2],
            "写循环要自己把帧写出去，不能等主任务回头来轮询"
        );

        assert!(handle.close());
        task.await.expect("写任务正常结束").expect("正常写完");
    }

    /// 关掉之后队列里不再有帧：`send` 的「看标记」与「入队」必须在同一个临界区里。
    #[test]
    fn nothing_is_queued_behind_a_close_from_another_handle() {
        let mut queue = channel();
        let other = queue.handle.clone();

        assert!(other.close());
        assert!(!queue.handle.send(vec![1], None), "队列关了就不再收帧");
        assert!(matches!(queue.receiver.try_recv(), Ok(Outbound::Close)));
        assert!(
            queue.receiver.try_recv().is_err(),
            "Close 后面不能再排着帧：写循环收到 Close 就收摊"
        );
    }

    /// 发送方与关闭方抢在一起：`send` 返回 `true` 的帧必须全部写出去，一条都不能丢。
    #[tokio::test]
    async fn a_concurrent_close_never_drops_a_frame_a_send_accepted() {
        const ROUNDS: usize = 60;
        const SENDERS: usize = 8;
        const MAX_FRAMES: u32 = 20_000;
        const FRAME_LEN: usize = 4;

        for round in 0..ROUNDS {
            let written = Arc::new(Mutex::new(Vec::new()));
            let queue = channel();
            let handle = queue.handle.clone();
            let loop_fut = run(
                Recorder(Arc::clone(&written)),
                queue.receiver,
                Arc::new(SharedTiming::default()),
                Arc::clone(&queue.backlog),
            );

            // 所有线程同时起跑，发送方一直发到队列关掉为止：关闭那一刻正有线程卡在「看标记」与
            // 「入队」之间。
            let start = Arc::new(Barrier::new(SENDERS + 1));
            let accepted = Arc::new(Mutex::new(Vec::new()));
            let workers: Vec<_> = (0..SENDERS)
                .map(|id| {
                    let handle = handle.clone();
                    let start = Arc::clone(&start);
                    let accepted = Arc::clone(&accepted);
                    std::thread::spawn(move || {
                        start.wait();
                        let mut sent = Vec::new();
                        for n in 0..MAX_FRAMES {
                            let frame = vec![round as u8, id as u8, (n >> 8) as u8, n as u8];
                            if !handle.send(frame.clone(), None) {
                                break;
                            }
                            sent.push(frame);
                        }
                        accepted.lock().expect("已收下名单").extend(sent);
                    })
                })
                .collect();
            let closer = {
                let handle = handle.clone();
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    for _ in 0..2_000 {
                        std::hint::spin_loop();
                    }
                    let _ = handle.close();
                })
            };
            for worker in workers {
                worker.join().expect("发送线程不该 panic");
            }
            closer.join().expect("关闭线程不该 panic");

            loop_fut.await.expect("写循环正常收摊");

            let mut want = accepted.lock().expect("已收下名单").clone();
            let mut got: Vec<Vec<u8>> = written
                .lock()
                .expect("记录缓冲")
                .chunks(FRAME_LEN)
                .map(<[u8]>::to_vec)
                .collect();
            want.sort();
            got.sort();
            assert_eq!(
                got, want,
                "第 {round} 轮：send 返回 true 的帧必须一条不丢地写出"
            );
        }
    }
}
