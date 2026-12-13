//! 用真实主机验证会话引擎：连一台主机、收几帧、发一次点击与一次改分辨率，把最新一帧存成 BMP。
//!
//! 这条链路是子项目 2 的验收依据，不是引擎本体：引擎在 `crates/rdp/src/session.rs` 里，本示例
//! 只是它的命令行外壳。
//!
//! ```shell
//! cargo run --release -p rdp_wall_rdp --example probe_connect -- --host 192.0.2.10 -u <用户名> -p <密码>
//! ```

#![allow(clippy::print_stdout)]

use std::fs::File;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdp_wall_rdp::command::SessionCommand;
use rdp_wall_rdp::frame::Frame;
use rdp_wall_rdp::input::{PointerButton, PointerEvent};
use rdp_wall_rdp::quality::{QualityChoice, QualityLevel};
use rdp_wall_rdp::{Engine, FrameReceiver, SessionParams, SessionStatus, StatusReceiver};

const HELP: &str = "\
用法:
  cargo run --release -p rdp_wall_rdp --example probe_connect -- --host <IP>
        [--port 3389] [-u administrator] [-p \"\"] [-W 1280] [-H 1024]
        [--seconds 6] [--resize 1024x768] [-o <输出.bmp>]
        [--quality 流畅|高清|超清|原画|自动] [--no-compression] [--no-audio]

  --quality         连接时请求的画质档位，默认「自动」（按往返延迟选）。
  --no-compression  不向服务端协商线路压缩，用来对照压缩前后的带宽与画面。
  --no-audio        不把目标机的声音搬到本机播放（默认搬过来，在本机的默认设备上放）。
";

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .init();

    let mut args = std::env::args().skip(1);
    let mut host = String::new();
    let mut port = 3389u16;
    let mut username = "administrator".to_string();
    let mut password = String::new();
    let mut width: u16 = 1280;
    let mut height: u16 = 1024;
    let mut seconds = 6u64;
    let mut resize: Option<(u16, u16)> = None;
    let mut output = String::from("probe-out.bmp");
    let mut quality = QualityChoice::Auto;
    let mut compression = true;
    let mut audio = true;

    while let Some(arg) = args.next() {
        let mut take = || args.next().ok_or_else(|| anyhow::anyhow!("{arg} 缺少参数"));
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--host" => host = take()?,
            "--port" => port = take()?.parse()?,
            "-u" | "--username" => username = take()?,
            "-p" | "--password" => password = take()?,
            "-W" => width = take()?.parse()?,
            "-H" => height = take()?.parse()?,
            "--seconds" => seconds = take()?.parse()?,
            "--quality" => {
                quality = match take()?.as_str() {
                    "流畅" => QualityChoice::Fixed(QualityLevel::Smooth),
                    "高清" => QualityChoice::Fixed(QualityLevel::High),
                    "超清" => QualityChoice::Fixed(QualityLevel::Ultra),
                    "原画" => QualityChoice::Fixed(QualityLevel::Original),
                    "自动" => QualityChoice::Auto,
                    other => {
                        anyhow::bail!("画质只能是 流畅、高清、超清、原画、自动，收到 {other:?}")
                    }
                };
            }
            "--no-compression" => compression = false,
            "--no-audio" => audio = false,
            "--resize" => {
                let text = take()?;
                let (w, h) = text
                    .split_once('x')
                    .ok_or_else(|| anyhow::anyhow!("--resize 要写成 宽x高，例如 1024x768"))?;
                resize = Some((w.parse()?, h.parse()?));
            }
            "-o" | "--output" => output = take()?,
            other => anyhow::bail!("未知参数 {other}\n{HELP}"),
        }
    }
    if host.is_empty() {
        anyhow::bail!("必须给出 --host\n{HELP}");
    }

    println!(
        "目标 {host}:{port}  用户 {username:?}  密码长度 {}  桌面 {width}×{height}",
        password.len()
    );

    let engine = Engine::new();
    let mut statuses = engine.subscribe_status();
    let mut frames = engine.frames("probe");

    engine.connect(SessionParams {
        host_id: "probe".to_owned(),
        host: host.clone(),
        port,
        username,
        password,
        width,
        height,
        accept_invalid_certificate: true,
        quality,
        compression,
        audio,
        ..SessionParams::default()
    })?;

    let mut latest = None;
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        drain_statuses(&mut statuses);
        if frames.has_changed().unwrap_or(false) {
            latest = frames.borrow_and_update().clone();
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let first = latest
        .clone()
        .ok_or_else(|| anyhow::anyhow!("一帧都没收到，界面还没画出来"))?;
    let (first_width, first_height) = {
        let picture = first.picture();
        println!(
            "收到画面 {}×{}（帧号 {}，本帧变化区域 {:?}）",
            picture.size().0,
            picture.size().1,
            picture.seq(),
            picture.dirty()
        );
        picture.size()
    };

    // 点击：走一遍输入编码与 fast-path 发送，画面有反应就说明这条路通了。
    let center_x = first_width / 2;
    let center_y = first_height / 2;
    for command in [
        SessionCommand::Pointer(PointerEvent::Moved {
            x: center_x,
            y: center_y,
        }),
        SessionCommand::Pointer(PointerEvent::Button {
            button: PointerButton::Left,
            pressed: true,
        }),
        SessionCommand::Pointer(PointerEvent::Button {
            button: PointerButton::Left,
            pressed: false,
        }),
    ] {
        if !engine.send("probe", command) {
            anyhow::bail!("会话已结束，输入发不出去");
        }
    }
    println!("已发送一次单击：({center_x}, {center_y})");
    wait_more(
        &mut statuses,
        &mut frames,
        &mut latest,
        Duration::from_secs(2),
    );

    if let Some((new_width, new_height)) = resize {
        engine.send(
            "probe",
            SessionCommand::Resize {
                width: new_width,
                height: new_height,
            },
        );
        println!("已请求改分辨率为 {new_width}×{new_height}，等待 4 秒");
        wait_more(
            &mut statuses,
            &mut frames,
            &mut latest,
            Duration::from_secs(4),
        );
    }

    let frame = latest.ok_or_else(|| anyhow::anyhow!("没有可保存的画面"))?;
    // 帧缓冲由会话线程改写：在锁内把整幅画面抄出来，然后立刻放开锁。
    let (width, height, pixels) = {
        let picture = frame.picture();
        (
            picture.size().0,
            picture.size().1,
            picture.pixels().to_vec(),
        )
    };
    write_bmp(
        Path::new(&output),
        u32::from(width),
        u32::from(height),
        &pixels,
    )?;
    println!("已保存 {output}（最终画面 {width}×{height}）");

    engine.disconnect("probe");
    std::thread::sleep(Duration::from_millis(500));
    drain_statuses(&mut statuses);
    Ok(())
}

/// 再等一会儿，只保留最新一帧（通道本身就是「最新值」语义，中间帧自动丢）。
fn wait_more(
    statuses: &mut StatusReceiver,
    frames: &mut FrameReceiver,
    latest: &mut Option<Arc<Frame>>,
    window: Duration,
) {
    let deadline = Instant::now() + window;
    while Instant::now() < deadline {
        drain_statuses(statuses);
        if frames.has_changed().unwrap_or(false) {
            *latest = frames.borrow_and_update().clone();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn drain_statuses(statuses: &mut StatusReceiver) {
    for update in statuses.drain() {
        match update.status {
            SessionStatus::Connected { width, height } => println!("状态：已连接 {width}×{height}"),
            SessionStatus::Connecting => println!("状态：连接中"),
            SessionStatus::Closed => println!("状态：已结束"),
            SessionStatus::Failed(detail) => println!("状态：失败\n{detail}"),
        }
    }
}

/// 24 位 BMP：不引入镜像库也能落盘，够人工核对画面。
fn write_bmp(path: &Path, width: u32, height: u32, rgba: &[u8]) -> anyhow::Result<()> {
    let row_bytes = width as usize * 3;
    let pixels = row_bytes * height as usize;
    const HEADER: u32 = 14;
    const INFO: u32 = 40;

    let mut file = File::create(path)?;
    let mut head = Vec::with_capacity((HEADER + INFO) as usize);
    head.extend_from_slice(b"BM");
    head.extend_from_slice(&(HEADER + INFO + pixels as u32).to_le_bytes());
    head.extend_from_slice(&0u32.to_le_bytes());
    head.extend_from_slice(&(HEADER + INFO).to_le_bytes());
    head.extend_from_slice(&INFO.to_le_bytes());
    head.extend_from_slice(&(width as i32).to_le_bytes());
    head.extend_from_slice(&(height as i32).to_le_bytes());
    head.extend_from_slice(&1u16.to_le_bytes());
    head.extend_from_slice(&24u16.to_le_bytes());
    head.extend_from_slice(&0u32.to_le_bytes());
    head.extend_from_slice(&(pixels as u32).to_le_bytes());
    head.extend_from_slice(&[0u8; 24]);
    file.write_all(&head)?;

    let mut row = vec![0u8; row_bytes];
    for y in (0..height as usize).rev() {
        for x in 0..width as usize {
            let src = &rgba[(y * width as usize + x) * 4..][..4];
            row[x * 3] = src[2];
            row[x * 3 + 1] = src[1];
            row[x * 3 + 2] = src[0];
        }
        file.write_all(&row)?;
    }
    Ok(())
}
