//! 每台主机一个会话任务：连接、收包、解码、发帧，同时接收 UI 指令。
//!
//! 本模块的 future 不是 `Send`（ironrdp-async 0.10 的连接序列带着 `&dyn PduHint` 跨 await），
//! 所以由 `engine` 放在专用线程里跑，而不是 spawn 到共享运行时。循环内部仍然用 `tokio::select!`
//! 让「服务端来包」与「UI 指令」平等竞争：鼠标动一下就得立刻发出去，不能排在一次读后面。帧以
//! 快照的形式放进 `frame::FrameSink`：界面跟不上时两块区域并成一块重新生成，只保留最新一张。
//!
//! 协议侧的参考实现是 ironrdp 自带的 ironrdp-client；这里按屏幕墙的需要做了取舍：指令在下发前
//! 先合并鼠标移动、断开时直接结束任务而不是等 ShutdownDenied。
//!
//! 线路与画面（设置里的「画质」「画面刷新率」在这里落地）：
//!
//! - **线路压缩**：向服务端协商 MPPC 压缩，画面数据在协议层先压再发，与参考实现的默认值一致。
//! - **画质**：颜色深度与桌面特效在连接时按档位谈定，见 `quality`。
//! - **只搬变化区域**：协议库每处理一包都会报告改写了画面上哪块区域。这里只把那块区域抄进
//!   帧缓冲（`frame`），界面也只重传那一块。
//! - **刷新上限**：设置里有上限时，上限之内的那一帧压到下一拍再发，期间的几帧并成最后一帧
//!   （`pacing`）。服务端发完一帧会等客户端的「帧确认」；确认跟着那一帧一起压着，服务端就
//!   不会越过客户端的处理速度——这是 RDP 里客户端能让服务端少发画面的唯一手段。
//! - **叫醒界面**：每发布一帧都调用一次 `Hooks::wake`。

use std::error::Error;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ironrdp_connector::connection_activation::{
    ConnectionActivationFactory, ConnectionActivationState,
};
use ironrdp_connector::general_err as connector_err;
use ironrdp_connector::{
    BitmapConfig, ClientConnector, ConnectionResult, ConnectorResult, ServerName,
};
use ironrdp_core::{WriteBuf, decode};
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::Action;
use ironrdp_pdu::gcc::KeyboardType;
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::mcs::McsMessage;
use ironrdp_pdu::rdp::capability_sets::{self, MajorPlatformType};
use ironrdp_pdu::rdp::client_info::CompressionType;
use ironrdp_pdu::rdp::headers::{
    ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu,
};
use ironrdp_pdu::x224::X224;
use ironrdp_session::custom_err;
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{
    ActiveStage, ActiveStageBuilder, ActiveStageOutput, GracefulDisconnectReason,
};
use ironrdp_tokio::{TokioFramed, single_sequence_step_read, split_tokio_framed};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::{MissedTickBehavior, interval};
use tracing::{debug, warn};

use crate::clipboard;
use crate::command::SessionCommand;
use crate::display;
use crate::engine::Wake;
use crate::error::{self, FailureDetail, SessionError};
use crate::frame::{self, Dirty, FrameBuffer, FrameSink};
use crate::gfx::GfxStatus;
use crate::pacing::{Due, Refresh};
use crate::quality::{PictureProfile, QualityChoice, QualityLevel};
use crate::stats::{self, LinkSetup, Sampler, SharedTiming, StatsUpdate};
use crate::writer::{self, WriteHandle, WriteQueue};

/// 一次连接需要的参数。密码由界面解出后传入，本模块不负责凭据存储。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionParams {
    /// 主机配置里的 ID，状态回报与日志都用它。
    pub host_id: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    /// 连接时的桌面尺寸，之后由 [`SessionCommand::Resize`] 调整。
    pub width: u16,
    pub height: u16,
    /// 对应设置里的「自动接受证书警告」。
    pub accept_invalid_certificate: bool,
    /// 画质档位；「自动」在连接时按往返延迟选，见 [`QualityChoice::resolve`]。
    pub quality: QualityChoice,
    /// 主机属性里另设的颜色深度上限（位）。比档位的色深低时以它为准。
    pub color_depth_cap: u16,
    /// 画面刷新上限与是否固定帧率。
    pub refresh: Refresh,
    /// 是否向服务端协商线路压缩。
    pub compression: bool,
    /// 是否把目标机的声音搬到本机播放（MS-RDPEA）。关掉时连接里不带 `rdpsnd` 通道，目标机
    /// 也就不送声音数据。
    pub audio: bool,
    /// 是否向服务端要图形管线（MS-RDPEGFX）动态通道。
    pub graphics_pipeline: bool,
    /// 这一路最多允许占用的硬解名额（来自设置）。
    pub hardware_decode_limit: u32,
    /// 图形管线要服务端用哪种 H.264 编码（决定解码器交 YUV 平面还是 RGBA，也决定读回量）。
    pub graphics_codec: crate::gfx::GraphicsCodec,
}

impl Default for SessionParams {
    fn default() -> Self {
        Self {
            host_id: String::new(),
            host: String::new(),
            port: 3389,
            username: String::new(),
            password: String::new(),
            width: 1920,
            height: 1080,
            accept_invalid_certificate: false,
            quality: QualityChoice::Auto,
            color_depth_cap: 32,
            refresh: Refresh::Auto,
            compression: true,
            audio: true,
            graphics_pipeline: true,
            hardware_decode_limit: 10,
            graphics_codec: crate::gfx::GraphicsCodec::default(),
        }
    }
}

/// 会话状态，界面据此画状态点、状态栏和失败详情。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStatus {
    Connecting,
    Connected {
        width: u16,
        height: u16,
    },
    /// 本地主动断开，或服务端正常结束会话。
    Closed,
    Failed(FailureDetail),
}

/// 状态变化通知。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusUpdate {
    pub host_id: String,
    pub status: SessionStatus,
}

/// 命令通道容量：只有获得焦点的那一路会转发输入，人类操作填不满它。
pub(crate) const COMMAND_CHANNEL_CAPACITY: usize = 512;

/// 一次 drain 最多取多少条指令，避免界面狂发时把服务端堵死。
const COMMAND_BATCH_LIMIT: usize = 64;

/// 重新激活后补发整屏刷新请求的轮数：每秒一次。超过几轮还没补齐的，多半是服务端不理会
/// 这条 PDU，再要也没有意义；画面已由「上一帧放大垫底」保证不是黑的。
const REFRESH_RETRY_ROUNDS: u8 = 3;

/// 等输入线程确认「已经停手」的上限。
///
/// 确认到了，`Hold` 之前已入队的输入帧才保证排在激活响应前面。等不到不卡死会话：记一条警告
/// 照常继续——输入线程已经不在、或者正被别的会话的一大批指令拖住时，等下去只会让握手变慢。
const HOLD_ACK_TIMEOUT: Duration = Duration::from_millis(200);

/// 写队列积压超过这个数就在日志里报警：正常情况下队列里只有几帧。
const BACKLOG_WARN_THRESHOLD: usize = 64;

/// 有异步解码结果在等时，隔多久去取一次。
const GFX_POLL_INTERVAL: Duration = Duration::from_millis(8);

/// 写任务的句柄：重新激活的握手是锁步的，写半边一断会话只能干等，所以每读一步都要盯着它。
type WriteTask = tokio::task::JoinHandle<Result<(), Box<dyn Error + Send + Sync>>>;

type BoxedStream = Box<dyn AsyncReadWrite + Unpin + Send + Sync>;
type Reader = TokioFramed<tokio::io::ReadHalf<BoxedStream>>;
type Writer = TokioFramed<tokio::io::WriteHalf<BoxedStream>>;

/// 会话线程在协议之外要用到的东西。
#[derive(Clone)]
pub(crate) struct Hooks {
    /// 一帧画面发布之后的回调：叫醒界面线程。
    wake: Option<Wake>,
    /// 固定帧率节拍共用时间轴的起点。所有会话用同一个，出帧才会落在同一批节拍上。
    clock_origin: Instant,
    /// 会话线程建好写队列后，把它交给输入线程。
    pub(crate) input_tx: mpsc::UnboundedSender<crate::input_worker::InputEvent>,
}

impl Hooks {
    pub(crate) fn new(
        wake: Wake,
        input_tx: mpsc::UnboundedSender<crate::input_worker::InputEvent>,
    ) -> Self {
        Self {
            wake: Some(wake),
            clock_origin: Instant::now(),
            input_tx,
        }
    }

    /// 不叫醒任何人的那一套：自己轮询帧通道的程序（探针示例）用。
    pub(crate) fn without_wake(
        input_tx: mpsc::UnboundedSender<crate::input_worker::InputEvent>,
    ) -> Self {
        Self {
            wake: None,
            clock_origin: Instant::now(),
            input_tx,
        }
    }

    fn wake(&self) {
        if let Some(wake) = &self.wake {
            wake();
        }
    }
}

/// 跑一路会话直到结束，返回最终状态。中间的「连接中 / 已连接」通过 `status` 广播，每秒的延迟、
/// 帧率与带宽通过 `stats` 广播。
pub(crate) async fn run(
    params: SessionParams,
    commands: mpsc::Receiver<SessionCommand>,
    frames: Arc<FrameSink>,
    status: broadcast::Sender<StatusUpdate>,
    stats: broadcast::Sender<StatsUpdate>,
    hooks: Hooks,
) -> SessionStatus {
    let host_id = params.host_id.clone();
    let mut params = params;
    // 命令接收端跨重试保留：界面握着的发送端不变，重连那一次照常能收到断开等指令。
    let mut commands = commands;
    loop {
        report(&status, &host_id, SessionStatus::Connecting);

        // 本机剪贴板监听住在它自己的线程上（见 clipboard::SessionClipboard::new），这里只留下
        // 收消息的一端与后端工厂。每次连接各建一个，重连时旧的那个随这一轮一起收摊。
        let mut clipboard = clipboard::SessionClipboard::new();
        let outcome = attempt(
            &params,
            &mut commands,
            &frames,
            &status,
            &stats,
            &hooks,
            &mut clipboard,
        )
        .await;

        if should_retry_without_compression(&params, &outcome) {
            // 线路压缩是这次新开的，个别服务端发来的慢速路径压缩数据协议库还解不了，连接后
            // 会报协议错误。这时不压缩再连一次——和原来一样能连上。界面的指标提示里能看到
            // 这一路的压缩已被关掉。
            warn!(host_id = %host_id, "协商线路压缩后出现协议错误，改为不压缩重连一次");
            params.compression = false;
            continue;
        }
        if should_retry_without_graphics_pipeline(&params, &outcome) {
            // 图形管线是新开的通道，个别服务端在能力协商或首帧上就报协议错误。这时关掉它再连
            // 一次——和原来一样能连上，界面的指标提示里能看到这一路的图形管线已被关掉。
            warn!(host_id = %host_id, "协商图形管线后出现协议错误，改为不开图形管线重连一次");
            params.graphics_pipeline = false;
            continue;
        }
        match &outcome {
            SessionStatus::Failed(detail) => {
                warn!(host_id = %host_id, code = detail.code, "会话结束于错误")
            }
            other => debug!(host_id = %host_id, ?other, "会话结束"),
        }
        return outcome;
    }
}

/// 会话以 `outcome` 告终：要不要关掉线路压缩再连一次？
///
/// 只在「开了压缩」且「败在协议上」时重连，而且最多一次（重连时压缩已关）。网络、证书、
/// 账号一类的问题与压缩无关，照原样报给使用者。
fn should_retry_without_compression(params: &SessionParams, outcome: &SessionStatus) -> bool {
    params.compression
        && matches!(outcome, SessionStatus::Failed(detail) if detail.code == error::PROTOCOL_FAILED)
}

/// 会话以 `outcome` 告终：要不要关掉图形管线再连一次？
///
/// 与压缩回退同一口径：只在「这次开了」且「败在协议上」时重连，而且最多一次。
fn should_retry_without_graphics_pipeline(params: &SessionParams, outcome: &SessionStatus) -> bool {
    params.graphics_pipeline
        && matches!(outcome, SessionStatus::Failed(detail) if detail.code == error::PROTOCOL_FAILED)
}

/// 连一次，并把会话跑到结束。
#[allow(clippy::too_many_arguments)]
async fn attempt(
    params: &SessionParams,
    commands: &mut mpsc::Receiver<SessionCommand>,
    frames: &Arc<FrameSink>,
    status: &broadcast::Sender<StatusUpdate>,
    stats: &broadcast::Sender<StatsUpdate>,
    hooks: &Hooks,
    clipboard: &mut Option<clipboard::SessionClipboard>,
) -> SessionStatus {
    let stats = stats.clone();
    let hardware_decode = Arc::new(SharedTiming::default());
    match connect(params, clipboard.as_ref(), Arc::clone(&hardware_decode)).await {
        Err(source) => {
            let detail =
                error::describe(&error::classify(&params.host, params.port, source.as_ref()));
            warn!(host = %params.host, code = detail.code, "连接失败");
            SessionStatus::Failed(detail)
        }
        Ok(connected) => {
            let (reader, writer) = split_tokio_framed(connected.framed);
            let input_timing = Arc::new(SharedTiming::default());
            let sampler = Sampler::new(
                params.host_id.clone(),
                stats,
                connected.probe,
                Instant::now(),
                LinkSetup {
                    quality: connected.level.label(),
                    color_depth: u8::try_from(connected.profile.color_depth).unwrap_or(u8::MAX),
                    compression: params.compression,
                    graphics_pipeline: params.graphics_pipeline,
                    graphics_pipeline_active: connected
                        .gfx
                        .as_ref()
                        .is_some_and(GfxStatus::remote_confirmed),
                    hardware_decode_available: connected
                        .gfx
                        .as_ref()
                        .is_some_and(GfxStatus::local_h264),
                    hardware_decode_note: "等待解码器",
                },
                input_timing.clone(),
                hardware_decode,
            );
            let queue = writer::channel();
            active_session(
                params,
                connected.result,
                reader,
                writer,
                queue,
                input_timing,
                commands,
                frames,
                status,
                clipboard,
                sampler,
                hooks,
                connected.gfx,
            )
            .await
        }
    }
}

fn report(status: &broadcast::Sender<StatusUpdate>, host_id: &str, value: SessionStatus) {
    // 没人订阅时 send 会报错（例如探针示例已经退订），这里不需要处理。
    let _ = status.send(StatusUpdate {
        host_id: host_id.to_owned(),
        status: value,
    });
}

/// 没有 Kerberos KDC 可问：NTLM 场景走不到这里，走到就说明给了一个需要 KDC 的域账号。
struct NoopNetworkClient;

impl ironrdp_tokio::NetworkClient for NoopNetworkClient {
    async fn send(
        &mut self,
        request: &ironrdp_connector::sspi::generator::NetworkRequest,
    ) -> ConnectorResult<Vec<u8>> {
        let _ = request;
        Err(connector_err!(
            "本工程未接入 Kerberos KDC 网络访问，无法处理该协议的认证请求"
        ))
    }
}

trait AsyncReadWrite: AsyncRead + AsyncWrite {}
impl<T> AsyncReadWrite for T where T: AsyncRead + AsyncWrite {}

/// 连接成功后交给活动阶段的东西：协议结果、升级后的帧通道、这一连接的计量入口，以及这次
/// 实际谈定的画质。
struct Connected {
    result: ConnectionResult,
    framed: TokioFramed<BoxedStream>,
    /// 复制出来的连接句柄；复制不到时这一路只剩帧率可看。
    probe: Option<stats::TcpProbe>,
    level: QualityLevel,
    profile: PictureProfile,
    /// 图形管线状态：重置信号、远端是否确认、本机硬解是否建起来；没开管线时为 `None`。
    gfx: Option<GfxStatus>,
}

/// TCP → TLS →（NLA）→ 连接序列。返回活动阶段需要的结果与升级后的帧通道。
async fn connect(
    params: &SessionParams,
    clipboard: Option<&clipboard::SessionClipboard>,
    hardware_decode: Arc<SharedTiming>,
) -> Result<Connected, Box<dyn Error + Send + Sync>> {
    let (stream, handshake) = open_socket(&params.host, params.port).await?;
    let client_addr = stream.local_addr()?;
    debug!(local = %client_addr, target = %format!("{}:{}", params.host, params.port), "开始连接");

    // 句柄要趁流还没被帧通道接管时复制：之后每秒的延迟与带宽都从它问系统要。
    let probe = stats::TcpProbe::clone_from(&stream);
    let mut framed = TokioFramed::new(stream);

    // 「自动」画质看的就是刚才那次 TCP 握手的往返延迟。
    let level = params.quality.resolve(Some(handshake));
    let profile = level.profile(params.color_depth_cap);
    let mut connector = ClientConnector::new(connector_config(params, profile), client_addr);
    let gfx = attach_static_channels(&mut connector, params, clipboard, hardware_decode);

    let should_upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector).await?;

    let (initial, leftover) = framed.into_inner();
    let policy = if params.accept_invalid_certificate {
        ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate
    } else {
        ironrdp_tls::CertificateValidation::Strict
    };
    let (tls_stream, server_cert) =
        ironrdp_tls::upgrade_with_certificate_validation(initial, &params.host, policy).await?;

    let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
    let erased: BoxedStream = Box::new(tls_stream);
    let mut upgraded_framed = TokioFramed::new_with_leftover(erased, leftover);

    let public_key = ironrdp_tls::extract_tls_server_public_key(&server_cert)
        .ok_or_else(|| connector_err!("服务端证书的公钥未按字节对齐"))?
        .to_vec();

    let outcome = ironrdp_tokio::connect_finalize(
        upgraded,
        connector,
        &mut upgraded_framed,
        &mut NoopNetworkClient,
        ServerName::new(params.host.clone()),
        public_key,
        None,
    )
    .await?;
    // connector 0.12 起 connect_finalize 返回 ConnectionOutcome（可能是服务端重定向）。
    // 本客户端不跟重定向，into_connected() 会把那种情况变成一条可读的错误。
    let result = outcome.into_connected()?;

    Ok(Connected {
        result,
        framed: upgraded_framed,
        probe,
        level,
        profile,
        gfx,
    })
}

/// 把本工程用到的静态虚拟通道挂到连接器上：动态分辨率、剪贴板，以及（开着时）远程声音。
///
/// 挂上去的通道会写进连接时发给服务端的通道清单，服务端只会往清单里的通道发数据。
///
/// 返回图形管线的三个状态信号；没开图形管线时为 `None`。
fn attach_static_channels(
    connector: &mut ClientConnector,
    params: &SessionParams,
    clipboard: Option<&clipboard::SessionClipboard>,
    hardware_decode: Arc<SharedTiming>,
) -> Option<GfxStatus> {
    let mut drdynvc =
        DrdynvcClient::new().with_dynamic_channel(DisplayControlClient::new(|capabilities| {
            debug!(?capabilities, "服务端支持动态分辨率");
            Ok(Vec::new())
        }));
    let mut gfx = None;
    if params.graphics_pipeline {
        let (client, status) = crate::gfx::client(
            &params.host_id,
            hardware_decode,
            params.hardware_decode_limit as usize,
            params.graphics_codec,
        );
        drdynvc = drdynvc.with_dynamic_channel(client);
        gfx = Some(status);
    }
    connector.attach_static_channel(drdynvc);
    if let Some(clipboard) = clipboard {
        connector.attach_static_channel(ironrdp_cliprdr::Cliprdr::new(clipboard.build_backend()));
    }
    if params.audio {
        connector.attach_static_channel(crate::audio::AudioChannel::new());
    }
    gfx
}

/// 解析地址、建立 TCP 连接，量下握手花了多久，然后关掉 Nagle 算法。
///
/// 两件事都是为了少等：
///
/// - **计时**要准：先把名字解析成地址再开始计时，域名解析的快慢不是到目标机的往返延迟。
/// - **Nagle**：系统默认会攒着小包不发，想凑成一个再发。远程桌面的上行几乎全是小包
///   （鼠标移动、按键、帧确认），攒一下就是凭空多等的几十毫秒。各层网络库都没有替我们关它，
///   所以这里显式关掉。
async fn open_socket(host: &str, port: u16) -> std::io::Result<(TcpStream, Duration)> {
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    if addrs.is_empty() {
        return Err(lookup_empty(host));
    }
    let started = Instant::now();
    let stream = TcpStream::connect(addrs.as_slice()).await?;
    let handshake = started.elapsed();
    stream.set_nodelay(true)?;
    Ok((stream, handshake))
}

/// 名字解析得通，却一个地址都没给。
///
/// 措辞里保留操作系统对「主机名不存在」的说法（`no such host`），错误分类据此把它归为名字
/// 解析失败，而不是端口不通。
fn lookup_empty(host: &str) -> std::io::Error {
    std::io::Error::other(format!("no such host: {host}（没有解析出任何地址）"))
}

fn connector_config(params: &SessionParams, profile: PictureProfile) -> ironrdp_connector::Config {
    ironrdp_connector::Config {
        credentials: ironrdp_connector::Credentials::UsernamePassword {
            username: params.username.clone(),
            password: params.password.clone(),
        },
        domain: None,
        // 两个都开：服务端强制 NLA 时走 CredSSP，没开 NLA 时退回 TLS，不必让用户再去设置里挑。
        enable_tls: true,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_layout: 2052,
        keyboard_functional_keys_count: 12,
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: ironrdp_connector::DesktopSize {
            width: params.width,
            height: params.height,
        },
        // 这些是连接器 0.12 新加的协商项：本客户端没有要声明的特别能力，保持默认值。
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        connection_type: ironrdp_pdu::gcc::ConnectionType::NotUsed,
        remote_application_mode: false,
        rail_support_level: capability_sets::RailSupportLevel::empty(),
        // 图形管线（EGFX）：开着时服务端改用显卡编码。解码器不可用时管线自己会把含 AVC 的
        // 能力集过滤掉，服务端退回 ClearCodec / progressive。
        support_dyn_vc_gfx_protocol: params.graphics_pipeline,
        // 颜色深度与「是否允许有损压缩」来自画质档位。编解码器的声明与不设置时相同：只声明
        // 协议库能解的 RemoteFX。
        bitmap: Some(BitmapConfig {
            lossy_compression: profile.lossy,
            color_depth: u32::from(profile.color_depth),
            codecs: capability_sets::client_codecs_capabilities(&[])
                .expect("空的编解码器名单一定合法"),
        }),
        client_build: 0,
        client_name: "RDP 屏幕墙".to_owned(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),
        platform: MajorPlatformType::WINDOWS,
        enable_server_pointer: false,
        request_data: None,
        autologon: false,
        // 线路压缩：MPPC 64K，与参考实现的默认值一致——各家服务端都支持，解压时不跨包保留
        // 状态。不开的话，画面数据按原始大小上网。
        compression_type: params.compression.then_some(CompressionType::K64),
        // 远程声音：开着时与 rdpsnd 通道一起生效（见 `attach_static_channels`）；关掉时告诉服务端
        // 不要把声音搬到本机。
        enable_audio_playback: params.audio,
        enable_audio_capture: false,
        pointer_software_rendering: true,
        multitransport_flags: None,
        // 桌面特效（墙纸、主题、动画……）随登录信息发给服务端，由画质档位决定。
        performance_flags: profile.performance_flags,
        hardware_id: None,
        license_cache: None,
        timezone_info: Default::default(),
        alternate_shell: String::new(),
        work_dir: String::new(),
    }
}

/// 等解码线程「结果出来了」的通知；没开图形管线时永不触发。
async fn wait_decode_ready(notify: Option<&tokio::sync::Notify>) {
    match notify {
        Some(notify) => notify.notified().await,
        None => std::future::pending::<()>().await,
    }
}

/// 压着帧确认的那个响应，是不是真的只是一条帧确认。
///
/// 快速路径那一包的响应里只可能有帧确认——协议库只在收到帧结束标记时往响应里写东西。但
/// 「压着不发」的前提是不能压错别的响应，所以照协议结构认一遍：认不出来的一律立刻发。
fn is_frame_ack(frame: &[u8]) -> bool {
    let Ok(message) = decode::<X224<McsMessage<'_>>>(frame) else {
        return false;
    };
    let McsMessage::SendDataRequest(request) = message.0 else {
        return false;
    };
    let Ok(header) = decode::<ShareControlHeader>(request.user_data.as_ref()) else {
        return false;
    };
    matches!(
        header.share_control_pdu,
        ShareControlPdu::Data(ShareDataHeader {
            share_data_pdu: ShareDataPdu::FrameAcknowledge(_),
            ..
        })
    )
}

/// 把快速路径那一包的响应从输出里单独拿出来（如果它是一条帧确认）。
///
/// 返回的这段字节由调用方决定立刻发还是跟着画面一起压着；其余输出照常立刻写出。
fn take_frame_ack(action: Action, outputs: &mut [ActiveStageOutput]) -> Option<Vec<u8>> {
    if action != Action::FastPath {
        return None;
    }
    match outputs.first_mut() {
        Some(ActiveStageOutput::ResponseFrame(bytes)) if is_frame_ack(bytes) => {
            let bytes = std::mem::take(bytes);
            outputs[0] = ActiveStageOutput::ResponseFrame(Vec::new());
            Some(bytes)
        }
        _ => None,
    }
}

/// 画面发布与帧确认的节奏状态。
#[derive(Debug)]
struct FrameFlow {
    refresh: Refresh,
    /// 上一帧发布的时刻。
    last_published: Option<Instant>,
    /// 被压着的那一帧该发的时刻。
    due: Option<Instant>,
    /// 跟着被压住的帧确认，按到达的先后排着；那一帧发布时一起发出。
    held_acks: Vec<Vec<u8>>,
}

impl FrameFlow {
    fn new(refresh: Refresh) -> Self {
        Self {
            refresh,
            last_published: None,
            due: None,
            held_acks: Vec::new(),
        }
    }

    /// 一帧画面在 `now` 到达：这一帧该不该立刻发布。
    ///
    /// 不该的话记下到点的时刻。随这一帧来的帧确认由调用方一起压着——服务端收不到确认就不会
    /// 把下一批画面发得比这里处理得快。
    fn admit(&mut self, now: Instant, origin: Instant) -> bool {
        match self.refresh.due(now, self.last_published, origin) {
            Due::Now => true,
            Due::At(at) => {
                // 已经压着一帧时以更早的那个时刻为准。
                self.due = Some(self.due.map_or(at, |pending| pending.min(at)));
                false
            }
        }
    }

    fn is_holding(&self) -> bool {
        self.due.is_some()
    }

    /// 随这一包到达的帧确认怎么走：返回它表示立刻发出，返回 `None` 表示跟着被压着的帧一起
    /// 压着（或者这一包本来就没有确认）。
    ///
    /// 画面刚刚发布时确认立刻发；有画面正被压着时——不管这一包带来的是那一帧的后续改动、
    /// 还是单独成包的帧结束标记——确认都留到那一帧发布时一起发。
    fn route_ack(&mut self, publish_now: bool, ack: Option<Vec<u8>>) -> Option<Vec<u8>> {
        let ack = ack?;
        if publish_now || !self.is_holding() {
            Some(ack)
        } else {
            self.held_acks.push(ack);
            None
        }
    }

    /// 被压着的那一帧到点了。
    fn take_due(&mut self) {
        self.due = None;
    }

    fn published(&mut self, now: Instant) {
        self.last_published = Some(now);
    }

    /// 画面换了尺寸：节奏从头算。压着的帧确认在这之前已经发出去了。
    fn restart(&mut self) {
        self.last_published = None;
        self.due = None;
    }
}

/// 把累计的变化同步进帧缓冲并通知界面，返回是否真的发出了一帧。
///
/// 只搬变化区域、只在有变化时才发：界面因此不必每帧重传整幅画面，也不会为没有改动的包
/// 白重绘一次。
fn publish_frame(
    buffer: &mut FrameBuffer,
    image: &DecodedImage,
    frames: &Arc<FrameSink>,
    sampler: &mut Sampler,
    hooks: &Hooks,
    now: Instant,
) -> bool {
    let started = Instant::now();
    let published = publish_frame_inner(buffer, image, frames, sampler, hooks, now);
    sampler.record_publish(started.elapsed());
    published
}

fn publish_frame_inner(
    buffer: &mut FrameBuffer,
    image: &DecodedImage,
    frames: &Arc<FrameSink>,
    sampler: &mut Sampler,
    hooks: &Hooks,
    now: Instant,
) -> bool {
    match buffer.publish(image.width(), image.height(), image.data(), now) {
        Ok(Some(region)) => {
            frames.publish(buffer.picture(), region);
            sampler.count_frame();
            hooks.wake();
            true
        }
        Ok(None) => false,
        Err(source) => {
            warn!(error = %source, "帧尺寸与画面不符，丢弃该帧");
            false
        }
    }
}

/// 协议库报告的一块区域（含右、下边界）换成本工程的说法（不含）。
fn region_of(rect: &InclusiveRectangle) -> frame::Region {
    frame::Region::new(
        u32::from(rect.left),
        u32::from(rect.top),
        u32::from(rect.right) + 1,
        u32::from(rect.bottom) + 1,
    )
}

/// 服务端声明的「整屏重绘」能力位（来自它的通用能力集，connector 0.12 的 ConnectionResult 带出来）。
#[derive(Clone, Copy, Default)]
struct RedrawSupport {
    refresh_rect: bool,
    suppress_output: bool,
}

impl RedrawSupport {
    fn any(self) -> bool {
        self.refresh_rect || self.suppress_output
    }
}

/// 活动阶段主循环。
#[allow(clippy::too_many_arguments)]
async fn active_session(
    params: &SessionParams,
    result: ConnectionResult,
    mut reader: Reader,
    writer: Writer,
    queue: WriteQueue,
    input_timing: Arc<SharedTiming>,
    commands: &mut mpsc::Receiver<SessionCommand>,
    frames: &Arc<FrameSink>,
    status: &broadcast::Sender<StatusUpdate>,
    clipboard: &mut Option<clipboard::SessionClipboard>,
    mut sampler: Sampler,
    hooks: &Hooks,
    gfx: Option<GfxStatus>,
) -> SessionStatus {
    let host_id = params.host_id.clone();
    let desktop_size = result.desktop_size;
    // 服务端在通用能力集里声明的两种「整屏重绘」能力位（connector 0.12 起才暴露）。
    // 重新激活后要不要整屏重画、能用哪种 PDU，全看这两位。
    let mut redraw = RedrawSupport {
        refresh_rect: result.refresh_rect_support,
        suppress_output: result.suppress_output_support,
    };
    let mut image = DecodedImage::new(PixelFormat::RgbA32, desktop_size.width, desktop_size.height);
    let mut buffer = FrameBuffer::new(desktop_size.width, desktop_size.height);
    let activation_factory = result.activation_factory;
    // 协商出来的压缩类型（没谈成压缩时为 `None`）。
    let compression = result.compression_type;
    let mut stage = ActiveStageBuilder {
        static_channels: result.static_channels,
        user_channel_id: result.user_channel_id,
        io_channel_id: result.io_channel_id,
        message_channel_id: result.message_channel_id,
        share_id: result.share_id,
        compression_type: compression,
        enable_server_pointer: result.enable_server_pointer,
        pointer_software_rendering: result.pointer_software_rendering,
    }
    .build();
    let mut flow = FrameFlow::new(params.refresh);
    let _ = hooks
        .input_tx
        .send(crate::input_worker::InputEvent::Attach {
            host_id: params.host_id.clone(),
            writer: queue.handle.clone(),
        });
    // 写循环单独成一个任务：会话任务停在任何一处时运行时都会轮询它。重新激活是锁步协议——服务端
    // 要先收到我们的响应才发下一条激活 PDU——写循环若只由主循环的 select! 轮询，握手响应会一直
    // 躺在队列里，而会话卡在读下一条上。
    let WriteQueue {
        handle: writes,
        receiver,
        backlog,
    } = queue;
    let mut write_loop: WriteTask =
        tokio::task::spawn(writer::run(writer, receiver, input_timing, backlog));
    // 重新激活后还要补发几次整屏刷新请求：`stats_tick`（每秒）扣一次，扣到 0 为止。
    let mut refresh_rounds: u8 = 0;

    report(
        status,
        &host_id,
        SessionStatus::Connected {
            width: desktop_size.width,
            height: desktop_size.height,
        },
    );

    // 本机剪贴板的通告由节拍驱动：复制之后最迟一拍通告到远端。锁超时清理慢一些没关系。
    let mut clipboard_announce = interval(clipboard::ANNOUNCE_INTERVAL);
    let mut clipboard_cleanup = interval(clipboard::TIMEOUT_CLEANUP_INTERVAL);
    // 每秒结算一次延迟、帧率与带宽。空闲的连接也要报：界面靠它把「延迟 12ms」维持在屏上。
    let mut stats_tick = interval(stats::STATS_INTERVAL);
    // 被压着的画面到点时唤醒。平时不参与竞争（见下面 select 的条件），有画面被压着才计时。
    let frame_timer = tokio::time::sleep(Duration::from_secs(3_600));
    tokio::pin!(frame_timer);
    // 异步解码的结果要定期取：管线只在有通道数据时才顺带取一次，画面已经解完而服务端不再发包
    // 时，就只能靠这一支。
    let mut gfx_tick = interval(GFX_POLL_INTERVAL);
    // 空闲时这一支被条件禁用，定时器的截止时间会落在后面；默认的 Burst 会在恢复后连着补发
    // 几千次空取，把「解码」那一格的平均值拖向 0。
    gfx_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // 图形管线要的是「进程内单调时钟的毫秒读数」，与帧节拍用的那个时间轴无关。
    let monotonic_origin = Instant::now();
    // 解码线程一有结果就通知这里：不必等 8ms 的轮询节拍（解码通常 1ms 内就完）。
    let decode_ready = gfx.as_ref().map(|status| Arc::clone(&status.decode_ready));

    let status = 'session: loop {
        let gfx_pending = stage
            .get_dvc::<ironrdp_egfx::client::GraphicsPipelineClient>()
            .is_some_and(|gfx| gfx.processor().has_pending_decodes());

        let (outputs, ack, flush_held) = tokio::select! {
            outcome = &mut write_loop => {
                break match outcome {
                    Ok(Err(source)) => failed_classified(params, source.as_ref()),
                    Ok(Ok(())) => failed(SessionError::SessionEnded {
                        reason: "写出通道已结束".to_owned(),
                    }),
                    // 写任务被取消或 panic：连接已经不可信，按会话结束处理。
                    Err(source) => failed(SessionError::SessionEnded {
                        reason: format!("写出通道异常结束：{source}"),
                    }),
                };
            }

            frame = reader.read_pdu() => {
                let (action, payload) = match frame {
                    Ok(read) => read,
                    Err(source) if source.kind() == std::io::ErrorKind::UnexpectedEof => {
                        break failed(SessionError::SessionEnded {
                            reason: "与目标机的连接已中断".to_owned(),
                        });
                    }
                    Err(source) => break failed_classified(params, &source),
                };
                let decode_started = Instant::now();
                let mut outputs = match stage.process(&mut image, action, &payload, None) {
                    Ok(outputs) => outputs,
                    Err(source) => {
                        warn!(error = %source, "处理服务端数据帧失败");
                        break failed(SessionError::Protocol { reason: source.to_string() });
                    }
                };
                sampler.record_decode(decode_started.elapsed());
                let ack = take_frame_ack(action, &mut outputs);
                (outputs, ack, false)
            }

            command = commands.recv() => {
                let Some(first) = command else {
                    // 界面已放手（不再持有命令发送端），这一路没有存在意义了。
                    break SessionStatus::Closed;
                };
                let mut pending = vec![first];
                while pending.len() < COMMAND_BATCH_LIMIT {
                    let Ok(next) = commands.try_recv() else { break };
                    pending.push(next);
                }

                let mut outputs = Vec::new();
                for command in pending {
                    match command {
                        // 键鼠由 `engine::route` 分到输入线程上，走到这里说明分流漏了：宁可不发，
                        // 也不能在会话线程上再编一次输入。
                        SessionCommand::Pointer(_) | SessionCommand::Keyboard(_) => {}
                        SessionCommand::Resize { width, height } => {
                            outputs.extend(request_resize(&mut stage, width, height));
                        }
                        SessionCommand::Disconnect => {
                            match stage.graceful_shutdown() {
                                Ok(mut shutdown) => outputs.append(&mut shutdown),
                                Err(source) => warn!(error = %source, "生成断开请求失败"),
                            }
                            queue_outputs(&writes, &outputs);
                            writes.close();
                            break 'session SessionStatus::Closed;
                        }
                    }
                }
                (outputs, None, false)
            }

            message = clipboard::SessionClipboard::next_message(&mut *clipboard) => {
                let outputs = match (message, clipboard.as_ref()) {
                    (Some(message), Some(clipboard)) => clipboard.translate(&mut stage, message),
                    // 通道已经关闭：next_message 已把监听关掉，这里无事可做。
                    _ => Vec::new(),
                };
                (outputs, None, false)
            }

            _ = clipboard_announce.tick() => {
                // 本机复制了文字、图片或文件（含往格子里拖文件），序列号一变就在这一拍通告远端。
                let outputs = match clipboard.as_ref() {
                    Some(clipboard) => clipboard.announce(&mut stage),
                    None => Vec::new(),
                };
                (outputs, None, false)
            }

            _ = clipboard_cleanup.tick() => {
                (clipboard::drive_timeouts(&mut stage), None, false)
            }

            _ = stats_tick.tick() => {
                // 「本机要了」「本机硬解建起来」「远端确认」是三件事，每次结算都刷新一遍。
                // 桌面程序不接 tracing，后端建不起来时把原因也一并送到悬停提示里。
                let local_h264 = gfx.as_ref().is_some_and(GfxStatus::local_h264);
                let reason = gfx.as_ref().and_then(GfxStatus::local_reason);
                let note = if local_h264 {
                    "可用"
                } else if reason.as_deref().is_some_and(|text| {
                    text.contains("没有可用的 H.264 解码器")
                        || text.contains("没有能走显卡的 H.264 解码器")
                }) {
                    "没有显卡解码器"
                } else if reason.is_some() {
                    "初始化失败"
                } else {
                    "名额已满或初始化中"
                };
                sampler.set_gfx_status(
                    params.graphics_pipeline,
                    gfx.as_ref().is_some_and(GfxStatus::remote_confirmed),
                    local_h264,
                    note,
                );
                sampler.publish(Instant::now());
                // 写队列积压纳入日志（规格 §8）：积压说明上行线路慢，那是网络问题不是本工程的问题。
                let backlog = writes.backlog();
                debug!(host_id = %params.host_id, backlog, "写队列积压");
                if backlog > BACKLOG_WARN_THRESHOLD {
                    warn!(
                        host_id = %params.host_id,
                        backlog,
                        "写队列积压超过阈值：上行线路跟不上"
                    );
                }
                // 攒了整整一秒还没等到下一帧的改动（协议库报「没有改动画面」的那种），这时发
                // 出去：万一那一格真的变了，不能一直等下去。
                if !flow.is_holding() && buffer.has_pending() {
                    let now = Instant::now();
                    publish_frame(&mut buffer, &image, frames, &mut sampler, hooks, now);
                    flow.published(now);
                }
                // 重新激活后没画满整屏就再要一次：每秒一次、最多几轮；一旦确认画满就停。
                if refresh_rounds > 0 {
                    if buffer.is_covered() {
                        refresh_rounds = 0;
                    } else {
                        refresh_rounds -= 1;
                        request_full_redraw(&stage, &writes, buffer.width(), buffer.height(), redraw);
                    }
                }
                (Vec::new(), None, false)
            }

            _ = &mut frame_timer, if flow.is_holding() => {
                // 被刷新上限压着的那一帧到点了：发布，跟着压着的帧确认也在这一轮发出。
                flow.take_due();
                let now = Instant::now();
                publish_frame(&mut buffer, &image, frames, &mut sampler, hooks, now);
                flow.published(now);
                (Vec::new(), None, true)
            }

            _ = gfx_tick.tick(), if gfx_pending => {
                let started = Instant::now();
                let now = ironrdp_core::MonotonicInstant::from_millis(
                    u64::try_from(monotonic_origin.elapsed().as_millis()).unwrap_or(u64::MAX),
                );
                let outputs = match stage.poll_graphics_pipeline(&mut image, now) {
                    Ok(outputs) => outputs,
                    Err(source) => {
                        warn!(error = %source, "取回异步解码结果失败");
                        break failed(SessionError::Protocol { reason: source.to_string() });
                    }
                };
                sampler.record_decode(started.elapsed());
                (outputs, None, false)
            }

            _ = wait_decode_ready(decode_ready.as_deref()), if gfx_pending => {
                let started = Instant::now();
                let now = ironrdp_core::MonotonicInstant::from_millis(
                    u64::try_from(monotonic_origin.elapsed().as_millis()).unwrap_or(u64::MAX),
                );
                let outputs = match stage.poll_graphics_pipeline(&mut image, now) {
                    Ok(outputs) => outputs,
                    Err(source) => {
                        warn!(error = %source, "取回异步解码结果失败");
                        break failed(SessionError::Protocol { reason: source.to_string() });
                    }
                };
                sampler.record_decode(started.elapsed());
                (outputs, None, false)
            }
        };

        if !queue_outputs(&writes, &outputs) {
            break failed(SessionError::SessionEnded {
                reason: "写出通道已结束".to_owned(),
            });
        }
        if flush_held && !queue_acks(&writes, &mut flow.held_acks) {
            break failed(SessionError::SessionEnded {
                reason: "写出通道已结束".to_owned(),
            });
        }

        // 这一包改写了画面上哪些地方：几块区域的并集。
        let mut dirty: Dirty = None;
        for output in &outputs {
            if let ActiveStageOutput::GraphicsUpdate(rect) = output {
                frame::grow(&mut dirty, region_of(rect));
            }
        }

        for output in outputs {
            match output {
                ActiveStageOutput::ResponseFrame(_) => {}
                // 改动范围已经在上面收进 `dirty`，等这一轮的写出完成后统一处理。
                ActiveStageOutput::GraphicsUpdate(_) => {}
                ActiveStageOutput::DeactivateAll => {
                    debug!("收到 Deactivate All，执行重新激活");
                    // 先让输入线程停手，并等它确认已经停手：接下来的重新激活是锁步握手，服务端在
                    // 等我们的「确认激活」，这条连接上不该夹着输入帧。等确认之后才入队压着的帧
                    // 确认，因此 `Hold` 之前已入队的输入帧都排在激活响应前面。
                    let (held_tx, held_rx) = oneshot::channel();
                    if hooks
                        .input_tx
                        .send(crate::input_worker::InputEvent::Hold {
                            host_id: params.host_id.clone(),
                            ack: held_tx,
                        })
                        .is_err()
                    {
                        warn!(
                            host_id = %params.host_id,
                            "输入线程已不在，无从确认暂停，照常继续重新激活"
                        );
                    } else {
                        match tokio::time::timeout(HOLD_ACK_TIMEOUT, held_rx).await {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) => warn!(
                                host_id = %params.host_id,
                                "输入线程没有确认暂停（已退出），照常继续重新激活"
                            ),
                            Err(_) => warn!(
                                host_id = %params.host_id,
                                timeout_ms = HOLD_ACK_TIMEOUT.as_millis() as u64,
                                "输入线程迟迟没有确认暂停，照常继续重新激活"
                            ),
                        }
                    }
                    // 压着的帧确认先发出去：接下来的重新激活期间，服务端在等我们的
                    // 「确认激活」，这条连接上不该夹着迟到的帧确认。
                    if !queue_acks(&writes, &mut flow.held_acks) {
                        break 'session failed(SessionError::SessionEnded {
                            reason: "写出通道已结束".to_owned(),
                        });
                    }
                    match reactivate(
                        &mut reader,
                        &writes,
                        &mut write_loop,
                        &activation_factory,
                        &mut image,
                        &mut stage,
                    )
                    .await
                    {
                        Ok((width, height, support)) => {
                            // 握手结束，输入线程恢复编码发送。出错的那条路不必恢复：会话随即
                            // 结束，由既有的 `Detach` 收尾。
                            let _ = hooks
                                .input_tx
                                .send(crate::input_worker::InputEvent::Resume {
                                    host_id: params.host_id.clone(),
                                });
                            redraw = support;
                            // 与输出循环之后那段「图形管线 ResetGraphics 改尺寸」的处理看着几乎
                            // 一样，差异是刻意的，别顺手合并或互抄：这条路还要兜住「尺寸没变」的
                            // 重新激活（保留像素、只作废缓冲），并且一直按服务端声明过的能力去要整屏
                            // 重画（`request_full_redraw`，外加 `refresh_rounds` 的补要几轮）——
                            // 重新激活之后服务端可能根本不重画。EGFX 那条路上是分工的：换尺寸那一块
                            // 自己不要整屏重画（画面由图形管线自己推），真正补要的是再往下「图形输出
                            // 被重置」那一块，它照旧发一次请求并把 `refresh_rounds` 置满，那是防服务端
                            // 不主动重画的有意双保险，别把它当成多余的重绘删掉。这段是一期代码，还没
                            // 在真实服务端上验证过，合并会连带改掉它的行为，风险大于重复本身。
                            let same_size = (width, height) == (buffer.width(), buffer.height());
                            // 换尺寸时先把旧画面留着：新缓冲是黑的，用它放大垫底。
                            let previous = if same_size {
                                None
                            } else {
                                buffer.snapshot_pixels()
                            };
                            if same_size {
                                // 尺寸没变：保留已有像素，屏幕上不闪黑。
                                buffer.invalidate();
                            } else {
                                buffer = FrameBuffer::new(width, height);
                                if let Some((src_width, src_height, pixels)) = previous {
                                    buffer.seed_scaled(
                                        &pixels,
                                        src_width,
                                        src_height,
                                        Instant::now(),
                                    );
                                    // 立刻把垫底图交给界面：别等下一次真实更新才建纹理。
                                    frames.publish(
                                        buffer.picture(),
                                        frame::Region::full(u32::from(width), u32::from(height)),
                                    );
                                    hooks.wake();
                                }
                            }
                            flow.restart();
                            report(status, &host_id, SessionStatus::Connected { width, height });
                            // 服务端对「重新激活后要不要整屏重画」只是 SHOULD，且两种恢复 PDU 各看
                            // 自己的能力位。按它声明过的来（新版会话库 request_full_redraw：优先
                            // Suppress Output 开关，其次 Refresh Rect），没画满就每秒再要，最多
                            // 几轮（见 stats_tick 分支）。
                            request_full_redraw(&stage, &writes, width, height, redraw);
                            refresh_rounds = if redraw.any() {
                                REFRESH_RETRY_ROUNDS
                            } else {
                                0
                            };
                        }
                        Err(source) => {
                            break 'session failed(SessionError::Protocol {
                                reason: source.to_string(),
                            });
                        }
                    }
                }
                ActiveStageOutput::Terminate(reason) => break 'session terminated(&reason),
                ActiveStageOutput::PointerDefault
                | ActiveStageOutput::PointerHidden
                | ActiveStageOutput::PointerPosition { .. }
                | ActiveStageOutput::PointerBitmap(_) => {
                    // 连接时关掉了服务端指针绘制，指针由界面自己画。
                }
                // RemoteApp 窗口的画面不在会话图里，本工程不支持窗口化，保持忽略。
                ActiveStageOutput::WindowSurfaceUpdates(_) => {}
                // 新版会话库另外几种输出（监视器布局、窗口化订单等），本界面用不到。
                _ => {}
            }
        }

        // 图形管线的 ResetGraphics 会直接改解码图的尺寸，这是重新激活之外第二条改尺寸的路。
        // 缓冲与解码图尺寸不一致时 `FrameBuffer::publish` 会一直报「帧尺寸与画面不符」，
        // 所以这里换一块缓冲，用旧画面放大垫底。
        // 与上面 `DeactivateAll` 重新激活分支里那段换缓冲的处理看着几乎一样，差异是刻意的，别
        // 顺手合并或互抄：那里还要兜住「尺寸没变」的重新激活，并按服务端声明过的能力去要整屏
        // 重画（`request_full_redraw`，外加 `refresh_rounds` 的补要几轮），因为重新激活之后
        // 服务端可能根本不重画；这里只在尺寸真的变了时触发，本身不要整屏重画——ResetGraphics
        // 之后画面由图形管线自己推、会话库还会把第一条图形更新扩成整屏。真要补要整屏重画的是
        // 紧跟在下面的「图形输出被重置」那一块：它在缓冲降级之后照样按服务端声明过的能力发一次
        // 请求（并把 `refresh_rounds` 置满），那是防服务端不主动重画的兜底，属于有意的双保险，
        // 别照着这段注释把它「优化」掉。上面那段是一期代码，还没在真实服务端上验证过，合并会
        // 连带改掉它的行为，风险大于重复本身。
        if (image.width(), image.height()) != (buffer.width(), buffer.height()) {
            let (width, height) = (image.width(), image.height());
            let previous = buffer.snapshot_pixels();
            buffer = FrameBuffer::new(width, height);
            if let Some((src_width, src_height, pixels)) = previous {
                buffer.seed_scaled(&pixels, src_width, src_height, Instant::now());
                frames.publish(
                    buffer.picture(),
                    frame::Region::full(u32::from(width), u32::from(height)),
                );
                hooks.wake();
            }
            flow.restart();
            report(status, &host_id, SessionStatus::Connected { width, height });
        }

        // 图形输出被重置：解码图清空了，缓冲里留着的是旧像素。`invalidate()` 把它降级成
        // 「未确认画满」，但这只护住重置到第一条图形更新之间的空档：上游 `ironrdp-session` 0.14
        // 的 `ActiveStage::widen_to_full_refresh` 会把重置后的第一条图形更新扩成整屏并丢掉真实
        // damage 区域；那条更新一到，`note_dirty(全屏)` 又把 `covered` 置回真、排进整屏待同步，
        // `publish` 就会把重置清空过的画布整幅抄进缓冲，还没重绘的地方可能变成黑块。这里仍
        // 保留 `invalidate()` 与随后按服务端声明过的能力补要一次整屏重绘（防服务端不主动重画），
        // 但会不会出黑块要等真机确认（设计 §8 / 更新记录的真机待测清单）：上游把真实 damage
        // 抹成整屏后客户端手里没有可恢复的信息，真机复现之前不改 `frame.rs` 的同步语义。
        if gfx
            .as_ref()
            .is_some_and(|status| status.reset.swap(false, Ordering::SeqCst))
        {
            buffer.invalidate();
            if redraw.any() {
                request_full_redraw(&stage, &writes, buffer.width(), buffer.height(), redraw);
                refresh_rounds = REFRESH_RETRY_ROUNDS;
            }
        }

        if let Some(dirty) = dirty {
            buffer.note_dirty(dirty);
        }

        // 有真正的画面变化才谈发布。只有帧结束标记的那种更新（协议库报「左上角 1×1」）不值得
        // 惊动界面：记下，随下一帧或下一秒的指标节拍带出去。
        let now = Instant::now();
        let changed = dirty.is_some() && !buffer.pending_is_trivial();
        let publish_now = changed && flow.admit(now, hooks.clock_origin);
        if publish_now {
            publish_frame(&mut buffer, &image, frames, &mut sampler, hooks, now);
            flow.published(now);
        } else if changed {
            // 被刷新上限压着：到点由上面的定时器那一支发布。
            frame_timer.as_mut().reset(tokio::time::Instant::from_std(
                flow.due.expect("压着画面时一定记得到点时刻"),
            ));
        }

        // 帧确认跟着它所属的那一帧走。那一帧立刻发布，确认立刻发；那一帧被压着，确认一起
        // 压着——服务端收不到确认，就不会把画面发得比这里处理得快。帧结束标记单独成包时
        // （这一包没有画面、只有确认）也是如此。
        if let Some(ack) = flow.route_ack(publish_now, ack)
            && !writes.send(ack, None)
        {
            break failed(SessionError::SessionEnded {
                reason: "写出通道已结束".to_owned(),
            });
        }
    };

    // 收尾：把队列里剩下的帧写完（断开请求就排在里面）。写失败不改变已经定下的结局。
    // 不管从哪条路退出都要先关队列：写循环只有收到关闭才肯收摊，否则收尾只能干等满
    // WRITE_DRAIN。断开分支已经关过的话这里再关一次是空操作，返回值不用看。
    let _ = writes.close();
    // 写循环已是独立任务：select! 那一支拿走过结局时不能再等——已完成的 JoinHandle 再 poll 会
    // panic，所以先问一句它收摊了没有。
    if !write_loop.is_finished()
        && tokio::time::timeout(WRITE_DRAIN, &mut write_loop)
            .await
            .is_err()
    {
        // 上行真的卡在写里：不等了，把任务撤掉，免得旧连接的写半边一直挂着。
        write_loop.abort();
    }
    status
}

/// 会话结束时最多等写循环把队列清空多久。
const WRITE_DRAIN: Duration = Duration::from_millis(500);

fn failed(error: SessionError) -> SessionStatus {
    SessionStatus::Failed(error::describe(&error))
}

fn failed_classified(params: &SessionParams, source: &(dyn Error + 'static)) -> SessionStatus {
    failed(error::classify(&params.host, params.port, source))
}

/// 服务端主动结束：被顶下线一类的原因要显示出来，不能当成正常断开。
fn terminated(reason: &GracefulDisconnectReason) -> SessionStatus {
    match reason {
        GracefulDisconnectReason::UserInitiated | GracefulDisconnectReason::ServerInitiated => {
            SessionStatus::Closed
        }
        GracefulDisconnectReason::Other(description) => failed(SessionError::SessionEnded {
            reason: description.clone(),
        }),
    }
}

/// 请求远端改分辨率：尺寸先按协议限制规整，再交给 Display Control；通道不可用时保持当前尺寸。
fn request_resize(stage: &mut ActiveStage, width: u16, height: u16) -> Vec<ActiveStageOutput> {
    let Some(target) = display::normalize(u32::from(width), u32::from(height)) else {
        debug!(width, height, "尺寸无效，忽略这次分辨率请求");
        return Vec::new();
    };
    match stage.encode_resize(
        u32::from(target.width),
        u32::from(target.height),
        None,
        None,
    ) {
        Some(Ok(frame)) => {
            debug!(
                width = target.width,
                height = target.height,
                "已发送动态分辨率请求"
            );
            vec![ActiveStageOutput::ResponseFrame(frame)]
        }
        Some(Err(source)) => {
            warn!(error = %source, "动态分辨率请求编码失败");
            Vec::new()
        }
        None => {
            debug!("目标机不支持动态分辨率，保持当前画面尺寸");
            Vec::new()
        }
    }
}

/// 把这一轮的响应帧放进写队列；队列已经关掉时返回 `false`。
///
/// 空帧跳过：`take_frame_ack` 用空帧占位，表示「这一帧的确认另有去处」。
fn queue_outputs(writer: &WriteHandle, outputs: &[ActiveStageOutput]) -> bool {
    outputs.iter().all(|output| match output {
        ActiveStageOutput::ResponseFrame(frame) if !frame.is_empty() => {
            writer.send(frame.clone(), None)
        }
        _ => true,
    })
}

/// 把压着没发的帧确认按到达顺序放进写队列。
///
/// 一条都不丢：协议对「确认某一帧」是否顺带确认它前面的帧说法并不干脆，全部发出最稳——
/// 最多也只是多几个字节。
fn queue_acks(writer: &WriteHandle, held: &mut Vec<Vec<u8>>) -> bool {
    held.drain(..).all(|ack| writer.send(ack, None))
}

/// Deactivation-Reactivation Sequence：重新激活后桌面尺寸可能变了，能力位也可能更新。
///
/// 重新激活会换一套通道号 / 共享号：新版会话库的 `ActiveStage::reactivate` 把这些状态与
/// 内部解压器一起换过来，不再需要我们自己重建快速路径处理器（0.11 时代的补丁已并入上游）。
///
/// 每读一步都与写任务竞争：握手是锁步的，服务端在等我们的响应，写半边断掉时读这一边收不到
/// 任何东西，会话会一直挂到 TCP 自己放弃为止。
#[allow(clippy::too_many_arguments)]
async fn reactivate(
    reader: &mut Reader,
    writer: &WriteHandle,
    write_loop: &mut WriteTask,
    factory: &ConnectionActivationFactory,
    image: &mut DecodedImage,
    stage: &mut ActiveStage,
) -> Result<(u16, u16, RedrawSupport), Box<dyn Error + Send + Sync>> {
    let mut activation = factory.create();
    let mut buf = WriteBuf::new();
    loop {
        let written = step_or_write_failure(
            single_sequence_step_read(reader, &mut activation, &mut buf),
            write_loop,
        )
        .await?;
        if !written.is_nothing() && !writer.send(buf.filled().to_vec(), None) {
            return Err(Box::new(std::io::Error::other("写出通道已结束")));
        }
        if let ConnectionActivationState::Finalized {
            desktop_size,
            share_id,
            enable_server_pointer,
            pointer_software_rendering,
            static_channel_chunk_size,
            refresh_rect_support,
            suppress_output_support,
            ..
        } = activation.connection_activation_state()
        {
            *image =
                DecodedImage::new(PixelFormat::RgbA32, desktop_size.width, desktop_size.height);
            stage.reactivate(
                activation.io_channel_id(),
                activation.user_channel_id(),
                share_id,
                enable_server_pointer,
                pointer_software_rendering,
                static_channel_chunk_size,
            );
            return Ok((
                desktop_size.width,
                desktop_size.height,
                RedrawSupport {
                    refresh_rect: refresh_rect_support,
                    suppress_output: suppress_output_support,
                },
            ));
        }
    }
}

/// 重新激活里读下一步，同时盯着写任务：写任务先结束就报错，会话随即结束。
///
/// 写任务一旦被取走结局就不能再轮询（已完成的 `JoinHandle` 再 poll 会 panic），所以这里等到
/// 它就立刻返回错误，不再往下走。
async fn step_or_write_failure<S, T>(
    step: S,
    write_loop: &mut WriteTask,
) -> Result<T, Box<dyn Error + Send + Sync>>
where
    S: Future<Output = ConnectorResult<T>>,
{
    tokio::select! {
        outcome = &mut *write_loop => Err(write_loop_ended(outcome)),
        step = step => step.map_err(|source| -> Box<dyn Error + Send + Sync> {
            Box::new(custom_err!("重新激活序列", source))
        }),
    }
}

/// 写任务在握手期间结束了：把它的结局换算成一条错误。
fn write_loop_ended(
    outcome: Result<Result<(), Box<dyn Error + Send + Sync>>, tokio::task::JoinError>,
) -> Box<dyn Error + Send + Sync> {
    match outcome {
        Ok(Err(source)) => source,
        Ok(Ok(())) => Box::new(std::io::Error::other("写出通道在重新激活期间结束")),
        Err(source) => Box::new(std::io::Error::other(format!(
            "写出通道在重新激活期间异常结束：{source}"
        ))),
    }
}

/// 请服务端把整屏重画一遍：优先 Suppress Output 开关、其次 Refresh Rect（见
/// `ActiveStage::request_full_redraw`）。两种恢复 PDU 都要服务端在能力集里声明支持；
/// 没声明时不发（`request_full_redraw` 返回空列表）。
fn request_full_redraw(
    stage: &ActiveStage,
    writer: &WriteHandle,
    width: u16,
    height: u16,
    support: RedrawSupport,
) {
    if width == 0 || height == 0 || !support.any() {
        return;
    }
    match stage.request_full_redraw(width, height, support.refresh_rect, support.suppress_output) {
        Ok(frames) => {
            for frame in frames {
                if !writer.send(frame, None) {
                    warn!("发送整屏重绘请求失败：写出通道已结束");
                    return;
                }
            }
            debug!(width, height, "重新激活后已请求整屏重绘");
        }
        Err(source) => warn!(error = %source, "编码整屏重绘请求失败"),
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_pdu::codecs::rfx::FrameAcknowledgePdu;

    use super::*;

    fn config_for(level: QualityLevel, compression: bool) -> ironrdp_connector::Config {
        let params = SessionParams {
            quality: QualityChoice::Fixed(level),
            compression,
            ..SessionParams::default()
        };
        connector_config(&params, level.profile(32))
    }

    #[test]
    fn the_connector_config_follows_the_picture_profile() {
        let smooth = config_for(QualityLevel::Smooth, true);
        let bitmap = smooth.bitmap.as_ref().expect("画质档位总会给出位图配置");
        assert_eq!(bitmap.color_depth, 16);
        assert!(bitmap.lossy_compression, "流畅允许有损压缩");
        assert_eq!(smooth.compression_type, Some(CompressionType::K64));

        let high = config_for(QualityLevel::High, true);
        assert_eq!(
            high.bitmap.as_ref().map(|bitmap| bitmap.color_depth),
            Some(24)
        );
        assert!(!high.bitmap.expect("有位图配置").lossy_compression);

        let original = config_for(QualityLevel::Original, false);
        let bitmap = original.bitmap.as_ref().expect("有位图配置");
        assert_eq!(bitmap.color_depth, 32);
        assert!(!bitmap.lossy_compression);
        assert_eq!(
            original.compression_type, None,
            "关掉压缩后不再向服务端声明"
        );

        // 桌面特效确实进了连接配置。
        assert!(
            high.performance_flags
                .contains(ironrdp_pdu::rdp::client_info::PerformanceFlags::DISABLE_WALLPAPER)
        );
        assert!(
            !original
                .performance_flags
                .contains(ironrdp_pdu::rdp::client_info::PerformanceFlags::DISABLE_WALLPAPER)
        );

        // 其余与画质无关的项保持原样。
        assert_eq!(original.desktop_size.width, 1920);
        assert_eq!(original.desktop_size.height, 1080);
        assert!(original.enable_credssp);
    }

    #[test]
    fn default_params_are_the_conservative_choices() {
        let params = SessionParams::default();
        assert_eq!(params.quality, QualityChoice::Auto);
        assert_eq!(params.refresh, Refresh::Auto);
        assert_eq!(params.color_depth_cap, 32);
        assert!(params.compression, "默认开启线路压缩");
        assert!(params.audio, "默认把远程声音搬到本机播放");
    }

    /// 远程声音的开关要两处一起生效：通道挂不挂、登录信息里说不说「在本机放声音」。只改一处，
    /// 服务端会以为客户端要声音却又没有通道接。
    #[test]
    fn sound_is_negotiated_only_when_it_is_switched_on() {
        let mut params = SessionParams::default();
        let profile = QualityLevel::Ultra.profile(32);
        let addr: std::net::SocketAddr = "127.0.0.1:0".parse().expect("回环地址");

        let mut connector = ClientConnector::new(connector_config(&params, profile), addr);
        attach_static_channels(
            &mut connector,
            &params,
            None,
            Arc::new(SharedTiming::default()),
        );
        assert!(
            connector
                .get_static_channel_processor::<crate::audio::AudioChannel>()
                .is_some(),
            "开着时挂上 rdpsnd 通道"
        );
        assert!(connector_config(&params, profile).enable_audio_playback);

        params.audio = false;
        let mut connector = ClientConnector::new(connector_config(&params, profile), addr);
        attach_static_channels(
            &mut connector,
            &params,
            None,
            Arc::new(SharedTiming::default()),
        );
        assert!(
            connector
                .get_static_channel_processor::<crate::audio::AudioChannel>()
                .is_none(),
            "关掉时通道清单里没有 rdpsnd"
        );
        assert!(!connector_config(&params, profile).enable_audio_playback);
        // 与声音无关的通道不受影响。
        assert!(
            connector
                .get_static_channel_processor::<ironrdp_dvc::DrdynvcClient>()
                .is_some(),
            "动态分辨率的载体照常挂着"
        );
    }

    /// 图形管线开关原样传给连接器：关掉时连接里根本不提这个动态通道。
    #[test]
    fn the_connector_asks_for_the_graphics_pipeline_only_when_the_setting_is_on() {
        let mut params = SessionParams::default();
        assert!(
            connector_config(&params, crate::quality::QualityLevel::High.profile(32))
                .support_dyn_vc_gfx_protocol
        );

        params.graphics_pipeline = false;
        assert!(
            !connector_config(&params, crate::quality::QualityLevel::High.profile(32))
                .support_dyn_vc_gfx_protocol
        );
    }

    #[test]
    fn redraw_support_is_any_when_either_server_flag_is_on() {
        assert!(
            !RedrawSupport::default().any(),
            "两位都没给就没有可用的恢复手段"
        );
        assert!(
            RedrawSupport {
                refresh_rect: true,
                suppress_output: false
            }
            .any()
        );
        assert!(
            RedrawSupport {
                refresh_rect: false,
                suppress_output: true
            }
            .any()
        );
    }

    #[test]
    fn only_a_compressed_session_that_fails_in_the_protocol_is_retried() {
        let protocol = failed(SessionError::Protocol {
            reason: "解码失败".to_owned(),
        });
        let mut params = SessionParams::default();
        assert!(should_retry_without_compression(&params, &protocol));

        params.compression = false;
        assert!(
            !should_retry_without_compression(&params, &protocol),
            "已经是不压缩的连接：再试也是同样的结果"
        );

        let params = SessionParams::default();
        let refused = failed(SessionError::Tcp {
            host: "192.0.2.10".to_owned(),
            port: 3389,
            source: std::io::Error::other("拒绝连接"),
        });
        assert!(
            !should_retry_without_compression(&params, &refused),
            "网络问题与压缩无关"
        );
        let auth = failed(SessionError::Auth {
            reason: "拒绝".to_owned(),
        });
        assert!(!should_retry_without_compression(&params, &auth));
        assert!(!should_retry_without_compression(
            &params,
            &SessionStatus::Closed
        ));
        assert!(!should_retry_without_compression(
            &params,
            &SessionStatus::Connected {
                width: 1,
                height: 1
            }
        ));
    }

    /// 图形管线的回退与压缩回退同一口径：只在「这次开了」且「败在协议上」时重连一次。
    #[test]
    fn only_a_graphics_pipeline_session_that_fails_in_the_protocol_is_retried() {
        let protocol = failed(SessionError::Protocol {
            reason: "解码失败".to_owned(),
        });
        let params = SessionParams::default();
        assert!(should_retry_without_graphics_pipeline(&params, &protocol));

        let mut params = params;
        params.graphics_pipeline = false;
        assert!(
            !should_retry_without_graphics_pipeline(&params, &protocol),
            "已经是不开图形管线的连接：再试也是同样的结果"
        );

        let refused = failed(SessionError::Tcp {
            host: "192.0.2.10".to_owned(),
            port: 3389,
            source: std::io::Error::other("拒绝连接"),
        });
        assert!(!should_retry_without_graphics_pipeline(
            &SessionParams::default(),
            &refused
        ));
    }

    fn ack_frame(frame_id: u32) -> Vec<u8> {
        use ironrdp_pdu::rdp::headers::encode_share_data;
        let mut buf = WriteBuf::new();
        encode_share_data(
            1003,
            1003,
            0x1234,
            ShareDataPdu::FrameAcknowledge(FrameAcknowledgePdu { frame_id }),
            &mut buf,
        )
        .expect("帧确认一定能编码");
        buf.filled().to_vec()
    }

    #[test]
    fn a_frame_acknowledgement_is_recognised_by_its_structure() {
        assert!(is_frame_ack(&ack_frame(42)));

        // 别的 Share Data PDU（例如断开请求）不能被当成帧确认压住。
        let mut other = WriteBuf::new();
        ironrdp_pdu::rdp::headers::encode_share_data(
            1003,
            1003,
            0x1234,
            ShareDataPdu::ShutdownRequest,
            &mut other,
        )
        .expect("断开请求一定能编码");
        assert!(!is_frame_ack(other.filled()));

        // 残缺的、乱七八糟的字节一律认不出来。
        assert!(!is_frame_ack(&[]));
        assert!(!is_frame_ack(&[0x00, 0x01, 0x02]));
        let mut truncated = ack_frame(7);
        truncated.truncate(truncated.len() - 2);
        assert!(!is_frame_ack(&truncated));
    }

    #[test]
    fn the_frame_ack_is_separated_from_the_rest_of_a_fast_path_response() {
        let outputs = vec![
            ActiveStageOutput::ResponseFrame(ack_frame(9)),
            ActiveStageOutput::GraphicsUpdate(InclusiveRectangle {
                left: 0,
                top: 0,
                right: 3,
                bottom: 3,
            }),
        ];
        let mut outputs = outputs;
        let ack = take_frame_ack(Action::FastPath, &mut outputs);
        assert_eq!(ack.as_deref(), Some(ack_frame(9).as_slice()));
        assert_eq!(outputs.len(), 2, "输出条数不变，只是第一条被清空");
        assert!(matches!(&outputs[0], ActiveStageOutput::ResponseFrame(bytes) if bytes.is_empty()));
        assert!(matches!(outputs[1], ActiveStageOutput::GraphicsUpdate(_)));

        // 空响应（这一包没有帧结束标记）没有东西可拿。
        let mut empty = vec![ActiveStageOutput::ResponseFrame(Vec::new())];
        assert!(take_frame_ack(Action::FastPath, &mut empty).is_none());

        // 不是帧确认的响应、或者不是快速路径的包：原样留着，立刻发出。
        let mut shutdown = vec![ActiveStageOutput::ResponseFrame(ack_frame(1))];
        assert!(take_frame_ack(Action::X224, &mut shutdown).is_none());
        assert!(
            matches!(&shutdown[0], ActiveStageOutput::ResponseFrame(bytes) if *bytes == ack_frame(1)),
            "不是快速路径的包，响应原样留着"
        );

        let mut no_outputs: Vec<ActiveStageOutput> = Vec::new();
        assert!(take_frame_ack(Action::FastPath, &mut no_outputs).is_none());
    }

    #[test]
    fn without_a_cap_every_frame_goes_out_at_once_and_acks_are_never_held() {
        let base = Instant::now();
        let mut flow = FrameFlow::new(Refresh::Auto);
        assert!(flow.admit(base, base));
        flow.published(base);
        assert_eq!(flow.route_ack(true, Some(ack_frame(1))), Some(ack_frame(1)));
        assert!(flow.admit(base + Duration::from_micros(500), base));
        flow.published(base);
        assert_eq!(flow.route_ack(true, Some(ack_frame(2))), Some(ack_frame(2)));
        // 不设上限时画面永远是立刻发布的，确认不可能被压住。
        assert_eq!(
            flow.route_ack(false, Some(ack_frame(3))),
            Some(ack_frame(3))
        );
        assert!(!flow.is_holding());
        assert!(flow.held_acks.is_empty(), "不设上限时帧确认立刻发");
        assert_eq!(flow.route_ack(true, None), None, "这一包没有确认");
    }

    /// 一串帧确认里各是确认了第几帧。
    fn acked_ids(bytes: &[Vec<u8>]) -> Vec<u32> {
        bytes
            .iter()
            .map(|bytes| match decode::<X224<McsMessage<'_>>>(bytes) {
                Ok(X224(McsMessage::SendDataRequest(request))) => {
                    let header = decode::<ShareControlHeader>(&request.user_data);
                    match header {
                        Ok(ShareControlHeader {
                            share_control_pdu:
                                ShareControlPdu::Data(ShareDataHeader {
                                    share_data_pdu: ShareDataPdu::FrameAcknowledge(ack),
                                    ..
                                }),
                            ..
                        }) => ack.frame_id,
                        other => unreachable!("应是帧确认：{other:?}"),
                    }
                }
                other => unreachable!("应是 MCS 发送数据请求：{other:?}"),
            })
            .collect()
    }

    #[test]
    fn under_a_cap_the_frame_and_its_ack_wait_for_the_next_slot() {
        let base = Instant::now();
        let mut flow = FrameFlow::new(Refresh::capped(30, false));

        // 第一帧立刻发，确认也立刻发。
        assert!(flow.admit(base, base));
        flow.published(base);
        assert_eq!(flow.route_ack(true, Some(ack_frame(1))), Some(ack_frame(1)));
        assert!(flow.held_acks.is_empty());

        // 紧跟着到的两帧被压住，各自的帧确认按到达顺序排着。
        assert!(!flow.admit(base + Duration::from_millis(1), base));
        let first_due = flow.due;
        assert_eq!(flow.route_ack(false, Some(ack_frame(2))), None);
        assert!(!flow.admit(base + Duration::from_millis(5), base));
        assert_eq!(flow.due, first_due, "以更早的到点时刻为准");
        assert_eq!(flow.route_ack(false, Some(ack_frame(3))), None);
        assert!(flow.is_holding());
        assert_eq!(acked_ids(&flow.held_acks), vec![2, 3]);

        // 帧结束标记单独成包：这一包没有画面，只有确认——同样留到那一帧发布时一起发。
        assert_eq!(flow.route_ack(false, Some(ack_frame(4))), None);
        assert_eq!(
            acked_ids(&flow.held_acks),
            vec![2, 3, 4],
            "确认一条不丢，按先后顺序"
        );

        // 到点：发布，确认一起发出。
        flow.take_due();
        assert!(!flow.is_holding());
        flow.held_acks.clear();

        // 隔够一个周期之后的那一帧又立刻发，确认立刻发。
        flow.published(base + Duration::from_millis(11));
        assert!(flow.admit(base + Duration::from_millis(50), base));
        assert_eq!(flow.route_ack(true, Some(ack_frame(5))), Some(ack_frame(5)));
    }

    #[test]
    fn a_fixed_cap_holds_every_frame_until_the_shared_tick() {
        let base = Instant::now();
        let mut flow = FrameFlow::new(Refresh::capped(60, true));
        assert!(
            !flow.admit(base + Duration::from_millis(1), base),
            "固定节拍下第一帧也等到点"
        );
        assert_eq!(flow.due, Some(base + Duration::from_nanos(16_666_666)));

        // 换了分辨率之后节奏从头来，但已经压着的确认（早已发出）不受影响。
        flow.restart();
        assert!(!flow.is_holding());
        assert_eq!(flow.last_published, None);
    }

    #[test]
    fn under_a_fixed_cap_frames_arriving_in_one_tick_are_published_together() {
        let base = Instant::now();
        let mut flow = FrameFlow::new(Refresh::capped(144, true));

        // 同一个节拍里先后到了三帧：只压着一份，等到同一个时刻一起发。
        assert!(!flow.admit(base + Duration::from_micros(1), base));
        let due = flow.due.expect("压着画面时记得到点时刻");
        assert!(!flow.admit(base + Duration::from_micros(3), base));
        assert_eq!(flow.route_ack(false, Some(ack_frame(1))), None);
        assert_eq!(
            flow.due,
            Some(due),
            "后到的帧并入压着的那一帧，不另起一个时刻"
        );
        assert!(!flow.admit(base + Duration::from_micros(5), base));
        assert_eq!(flow.due, Some(due));

        // 到点发布。之后在下一个节拍里到的帧压到下一个节拍。
        flow.take_due();
        flow.published(due);
        flow.held_acks.clear();
        assert!(!flow.admit(due + Duration::from_micros(2), base));
        assert!(flow.due.is_some_and(|next| next > due));
    }

    #[test]
    fn hooks_wake_the_ui_only_when_one_was_registered() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let hooks = Hooks::new(
            Arc::new(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }),
            mpsc::unbounded_channel().0,
        );
        hooks.wake();
        hooks.wake();
        assert_eq!(hits.load(std::sync::atomic::Ordering::Relaxed), 2);

        // 没注册回调的那一套（探针用）调用多少次都只是空操作。
        Hooks::without_wake(mpsc::unbounded_channel().0).wake();
    }

    #[tokio::test]
    async fn the_socket_rejects_nagling_and_times_the_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("回环地址一定能监听");
        let port = listener.local_addr().expect("有地址").port();
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                // 收下就放着，等客户端断开。
                let _ = socket;
            }
        });

        let (stream, handshake) = open_socket("127.0.0.1", port)
            .await
            .expect("回环连接一定成功");
        assert!(
            stream.nodelay().expect("可查询 Nagle 状态"),
            "连接建好后应已关掉 Nagle"
        );
        assert!(
            handshake < Duration::from_secs(5),
            "握手计时应是一个正常的往返"
        );
        server.abort();

        // 对照：不经本模块直接建的连接，Nagle 是开着的——所以必须显式关。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("回环地址一定能监听");
        let port = listener.local_addr().expect("有地址").port();
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let _ = socket;
            }
        });
        let plain = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("回环连接一定成功");
        assert!(
            !plain.nodelay().expect("可查询 Nagle 状态"),
            "系统默认开着 Nagle"
        );
        server.abort();
    }

    #[test]
    fn a_host_without_any_address_is_reported_as_a_lookup_failure() {
        // 真实的解析失败取决于网络环境（开了代管的域名解析时，不存在的名字也能「解析」出一个
        // 地址），所以这里只验证这一类错误的措辞能被错误分类认出来。
        let error = lookup_empty("no-such-host.invalid");
        assert!(
            matches!(
                error::classify("no-such-host.invalid", 3389, &error),
                SessionError::Dns { host, .. } if host == "no-such-host.invalid"
            ),
            "应归为名字解析失败，而不是端口不通"
        );
    }

    #[test]
    fn inclusive_rectangles_become_exclusive_regions() {
        let rect = InclusiveRectangle {
            left: 3,
            top: 5,
            right: 10,
            bottom: 12,
        };
        assert_eq!(region_of(&rect), frame::Region::new(3, 5, 11, 13));
        // 协议库表示「没有改动」的那个矩形。
        let none = InclusiveRectangle {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        assert_eq!(region_of(&none), frame::Region::new(0, 0, 1, 1));
    }

    /// 一个已经跑完的写任务：结局由 `outcome` 决定。
    fn finished_write_task(outcome: Result<(), Box<dyn Error + Send + Sync>>) -> WriteTask {
        tokio::task::spawn(async move { outcome })
    }

    /// 写任务在重新激活读下一条服务端 PDU 期间结束：握手是锁步的，写半边断掉时读这一边收不到
    /// 任何东西，会话不能一直挂到 TCP 自己放弃。
    #[tokio::test]
    async fn a_write_task_that_ends_during_the_handshake_read_fails_the_reactivation() {
        let mut task = finished_write_task(Err(Box::new(std::io::Error::other("线路断了"))));
        // 读这一边永远等不到下一条 PDU。
        let step = std::future::pending::<ConnectorResult<u8>>();

        let error = step_or_write_failure(step, &mut task)
            .await
            .expect_err("写任务先结束就要报错");
        assert!(error.to_string().contains("线路断了"));
    }

    /// 写任务正常收摊（队列被关掉）同样算结束：没有写半边就发不出握手响应。
    #[tokio::test]
    async fn a_write_task_that_closes_during_the_handshake_read_fails_the_reactivation() {
        let mut task = finished_write_task(Ok(()));
        let step = std::future::pending::<ConnectorResult<u8>>();

        let error = step_or_write_failure(step, &mut task)
            .await
            .expect_err("写任务先结束就要报错");
        assert!(error.to_string().contains("写出通道"));
    }

    /// 读这一边先完成时照常返回；写任务还在跑不参与竞争的结果。
    #[tokio::test]
    async fn a_step_that_completes_first_is_returned_while_the_write_task_runs() {
        let mut task = tokio::task::spawn(async {
            std::future::pending::<()>().await;
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        });

        let value = step_or_write_failure(async { Ok::<u8, _>(7u8) }, &mut task)
            .await
            .expect("读这一边先完成");
        assert_eq!(value, 7);
    }

    /// 读这一边报错时按「重新激活序列」包一层，写任务的结局不影响它。
    #[tokio::test]
    async fn a_failing_step_is_reported_as_a_reactivation_error() {
        let mut task = tokio::task::spawn(async {
            std::future::pending::<()>().await;
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        });

        let error =
            step_or_write_failure(async { Err::<u8, _>(connector_err!("读不到")) }, &mut task)
                .await
                .expect_err("读失败要报错");
        assert!(error.to_string().contains("重新激活序列"));
    }
}
