//! 每台主机一个会话任务：连接、收包、解码、发帧，同时接收 UI 指令。
//!
//! 本模块的 future 不是 `Send`（ironrdp-async 0.10 的连接序列带着 `&dyn PduHint` 跨 await），
//! 所以由 `engine` 放在专用线程里跑，而不是 spawn 到共享运行时。循环内部仍然用 `tokio::select!`
//! 让「服务端来包」与「UI 指令」平等竞争：鼠标动一下就得立刻发出去，不能排在一次读后面。帧走
//! `watch` 通道，界面跟不上时自动丢中间帧，只保留最新一张。
//!
//! 协议侧的参考实现是 ironrdp 自带的 ironrdp-client；这里按屏幕墙的需要做了三点取舍：帧只发最新
//! 一张、指令在下发前先合并鼠标移动、断开时直接结束任务而不是等 ShutdownDenied。

use std::error::Error;
use std::sync::Arc;

use ironrdp::connector::connection_activation::{
    ConnectionActivationFactory, ConnectionActivationState,
};
use ironrdp::connector::general_err as connector_err;
use ironrdp::connector::{ClientConnector, ConnectionResult, ConnectorResult, ServerName};
use ironrdp::core::WriteBuf;
use ironrdp::displaycontrol::client::DisplayControlClient;
use ironrdp::dvc::DrdynvcClient;
use ironrdp::graphics::image_processing::PixelFormat;
use ironrdp::input::Database;
use ironrdp::pdu::gcc::KeyboardType;
use ironrdp::pdu::input::fast_path::FastPathInputEvent;
use ironrdp::pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp::session::custom_err;
use ironrdp::session::image::DecodedImage;
use ironrdp::session::{
    ActiveStage, ActiveStageBuilder, ActiveStageOutput, GracefulDisconnectReason,
};
use ironrdp_tokio::{FramedWrite, TokioFramed, single_sequence_step_read, split_tokio_framed};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::interval;
use tracing::{debug, warn};

use crate::clipboard;
use crate::command::{SessionCommand, coalesce};
use crate::display;
use crate::error::{self, FailureDetail, SessionError};
use crate::frame::{Frame, FrameBuffer};
use crate::input::{apply_keyboard, apply_pointer};
use crate::stats::{self, Sampler, StatsUpdate, TcpProbe};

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

type BoxedStream = Box<dyn AsyncReadWrite + Unpin + Send + Sync>;
type Reader = TokioFramed<tokio::io::ReadHalf<BoxedStream>>;
type Writer = TokioFramed<tokio::io::WriteHalf<BoxedStream>>;

/// 跑一路会话直到结束，返回最终状态。中间的「连接中 / 已连接」通过 `status` 广播，每秒的延迟、
/// 帧率与带宽通过 `stats` 广播。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    params: SessionParams,
    mut commands: mpsc::Receiver<SessionCommand>,
    frames: watch::Sender<Option<Arc<Frame>>>,
    status: broadcast::Sender<StatusUpdate>,
    stats: broadcast::Sender<StatsUpdate>,
) -> SessionStatus {
    let host_id = params.host_id.clone();
    report(&status, &host_id, SessionStatus::Connecting);

    // 剪贴板监听窗口属于当前这条线程，消息也得由这条线程泵，所以在会话任务里创建。
    let mut clipboard = clipboard::SessionClipboard::new();

    match connect(&params, clipboard.as_ref()).await {
        Err(source) => {
            let detail =
                error::describe(&error::classify(&params.host, params.port, source.as_ref()));
            warn!(host = %params.host, code = detail.code, "连接失败");
            SessionStatus::Failed(detail)
        }
        Ok(connected) => {
            let (reader, writer) = split_tokio_framed(connected.framed);
            let sampler = Sampler::new(
                host_id.clone(),
                stats,
                connected.probe,
                std::time::Instant::now(),
            );
            let outcome = active_session(
                params,
                connected.result,
                reader,
                writer,
                &mut commands,
                &frames,
                &status,
                &mut clipboard,
                sampler,
            )
            .await;
            match &outcome {
                SessionStatus::Failed(detail) => {
                    warn!(host_id = %host_id, code = detail.code, "会话结束于错误")
                }
                other => debug!(host_id = %host_id, ?other, "会话结束"),
            }
            outcome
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
        request: &ironrdp::connector::sspi::generator::NetworkRequest,
    ) -> ConnectorResult<Vec<u8>> {
        let _ = request;
        Err(connector_err!(
            "本工程未接入 Kerberos KDC 网络访问，无法处理该协议的认证请求"
        ))
    }
}

trait AsyncReadWrite: AsyncRead + AsyncWrite {}
impl<T> AsyncReadWrite for T where T: AsyncRead + AsyncWrite {}

/// 连接成功后交给活动阶段的三样东西：协议结果、升级后的帧通道、这条连接的计量入口。
struct Connected {
    result: ConnectionResult,
    framed: TokioFramed<BoxedStream>,
    /// 复制出来的连接句柄；复制不到时这一路只剩帧率可看。
    probe: Option<TcpProbe>,
}

/// TCP → TLS →（NLA）→ 连接序列。返回活动阶段需要的结果与升级后的帧通道。
async fn connect(
    params: &SessionParams,
    clipboard: Option<&clipboard::SessionClipboard>,
) -> Result<Connected, Box<dyn Error + Send + Sync>> {
    let stream = TcpStream::connect((params.host.as_str(), params.port)).await?;
    let client_addr = stream.local_addr()?;
    debug!(local = %client_addr, target = %format!("{}:{}", params.host, params.port), "开始连接");

    // 句柄要趁流还没被帧通道接管时复制：之后每秒的延迟与带宽都从它问系统要。
    let probe = TcpProbe::clone_from(&stream);
    let mut framed = TokioFramed::new(stream);
    let mut connector = ClientConnector::new(connector_config(params), client_addr);
    connector.attach_static_channel(DrdynvcClient::new().with_dynamic_channel(
        DisplayControlClient::new(|capabilities| {
            debug!(?capabilities, "服务端支持动态分辨率");
            Ok(Vec::new())
        }),
    ));
    if let Some(clipboard) = clipboard {
        connector.attach_static_channel(ironrdp::cliprdr::Cliprdr::new(
            clipboard.backend_factory().build_cliprdr_backend(),
        ));
    }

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

    let result = ironrdp_tokio::connect_finalize(
        upgraded,
        connector,
        &mut upgraded_framed,
        &mut NoopNetworkClient,
        ServerName::new(params.host.clone()),
        public_key,
        None,
    )
    .await?;

    Ok(Connected {
        result,
        framed: upgraded_framed,
        probe,
    })
}

fn connector_config(params: &SessionParams) -> ironrdp::connector::Config {
    ironrdp::connector::Config {
        credentials: ironrdp::connector::Credentials::UsernamePassword {
            username: params.username.clone(),
            password: params.password.clone(),
        },
        domain: None,
        // 两个都开：服务端强制 NLA 时走 CredSSP，没开 NLA 时退回 TLS，不必让用户再去设置里挑。
        enable_tls: true,
        enable_credssp: true,
        keyboard_type: KeyboardType::IbmEnhanced,
        keyboard_subtype: 0,
        keyboard_layout: 2052,
        keyboard_functional_keys_count: 12,
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: ironrdp::connector::DesktopSize {
            width: params.width,
            height: params.height,
        },
        bitmap: None,
        client_build: 0,
        client_name: "RDP 屏幕墙".to_owned(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),
        platform: MajorPlatformType::WINDOWS,
        enable_server_pointer: false,
        request_data: None,
        autologon: false,
        enable_audio_playback: false,
        compression_type: None,
        pointer_software_rendering: true,
        multitransport_flags: None,
        performance_flags: Default::default(),
        desktop_scale_factor: 0,
        hardware_id: None,
        license_cache: None,
        timezone_info: Default::default(),
        alternate_shell: String::new(),
        work_dir: String::new(),
    }
}

/// 活动阶段主循环。
#[allow(clippy::too_many_arguments)]
async fn active_session(
    params: SessionParams,
    result: ConnectionResult,
    mut reader: Reader,
    mut writer: Writer,
    commands: &mut mpsc::Receiver<SessionCommand>,
    frames: &watch::Sender<Option<Arc<Frame>>>,
    status: &broadcast::Sender<StatusUpdate>,
    clipboard: &mut Option<clipboard::SessionClipboard>,
    mut sampler: Sampler,
) -> SessionStatus {
    let host_id = params.host_id.clone();
    let desktop_size = result.desktop_size;
    let mut image = DecodedImage::new(PixelFormat::RgbA32, desktop_size.width, desktop_size.height);
    let mut buffer = FrameBuffer::new(desktop_size.width, desktop_size.height);
    let mut input = Database::new();
    let activation_factory = result.activation_factory;

    let mut stage = ActiveStageBuilder {
        static_channels: result.static_channels,
        user_channel_id: result.user_channel_id,
        io_channel_id: result.io_channel_id,
        message_channel_id: result.message_channel_id,
        share_id: result.share_id,
        compression_type: result.compression_type,
        enable_server_pointer: result.enable_server_pointer,
        pointer_software_rendering: result.pointer_software_rendering,
    }
    .build();

    report(
        status,
        &host_id,
        SessionStatus::Connected {
            width: desktop_size.width,
            height: desktop_size.height,
        },
    );

    // 剪贴板后端的事件挂在隐藏窗口的子类化过程里，本线程不取消息它就永远收不到；锁超时清理慢一些没关系。
    let mut clipboard_pump = interval(clipboard::MESSAGE_PUMP_INTERVAL);
    let mut clipboard_cleanup = interval(clipboard::TIMEOUT_CLEANUP_INTERVAL);
    // 每秒结算一次延迟、帧率与带宽。空闲的连接也要报：界面靠它把「延迟 12ms」维持在屏上。
    let mut stats_tick = interval(stats::STATS_INTERVAL);

    loop {
        let outputs = tokio::select! {
            frame = reader.read_pdu() => {
                let (action, payload) = match frame {
                    Ok(read) => read,
                    Err(source) if source.kind() == std::io::ErrorKind::UnexpectedEof => {
                        return failed(SessionError::SessionEnded {
                            reason: "与目标机的连接已中断".to_owned(),
                        });
                    }
                    Err(source) => return failed_classified(&params, &source),
                };
                match stage.process(&mut image, action, &payload) {
                    Ok(outputs) => outputs,
                    Err(source) => {
                        warn!(error = %source, "处理服务端数据帧失败");
                        return failed(SessionError::Protocol { reason: source.to_string() });
                    }
                }
            }

            command = commands.recv() => {
                let Some(first) = command else {
                    // 界面已放手（不再持有命令发送端），这一路没有存在意义了。
                    return SessionStatus::Closed;
                };
                let mut pending = vec![first];
                while pending.len() < COMMAND_BATCH_LIMIT {
                    let Ok(next) = commands.try_recv() else { break };
                    pending.push(next);
                }

                let mut outputs = Vec::new();
                for command in coalesce(pending) {
                    match command {
                        SessionCommand::Pointer(event) => {
                            outputs.extend(send_input(&mut stage, &mut image, apply_pointer(&mut input, event)));
                        }
                        SessionCommand::Keyboard(event) => {
                            outputs.extend(send_input(&mut stage, &mut image, apply_keyboard(&mut input, event)));
                        }
                        SessionCommand::Resize { width, height } => {
                            outputs.extend(request_resize(&mut stage, width, height));
                        }
                        SessionCommand::Disconnect => {
                            match stage.graceful_shutdown() {
                                Ok(mut shutdown) => outputs.append(&mut shutdown),
                                Err(source) => warn!(error = %source, "生成断开请求失败"),
                            }
                            if let Err(source) = write_all(&mut writer, &outputs).await {
                                warn!(error = %source, "发送断开请求失败");
                            }
                            return SessionStatus::Closed;
                        }
                    }
                }
                outputs
            }

            message = clipboard::SessionClipboard::next_message(&mut *clipboard) => {
                match message {
                    Some(message) => clipboard::outputs_for(&mut stage, message),
                    None => Vec::new(),
                }
            }

            _ = clipboard_pump.tick() => {
                clipboard::pump_messages();
                // 同一节拍查一次本地文件复制：序列号变了且剪贴板上有 CF_HDROP，就把文件组
                // 清单经消息通道发出去（见 clipboard::fileclip）。走通道是为了排在 native 刚发
                // 的文本 FormatList 之后，远端最终看到的是文件列表。
                if let Some(clipboard) = clipboard.as_ref() {
                    clipboard.poll_files();
                }
                Vec::new()
            }

            _ = clipboard_cleanup.tick() => clipboard::drive_timeouts(&mut stage),

            _ = stats_tick.tick() => {
                sampler.publish(std::time::Instant::now());
                Vec::new()
            }
        };

        if let Err(source) = write_all(&mut writer, &outputs).await {
            return failed_classified(&params, source.as_ref());
        }

        for output in outputs {
            match output {
                ActiveStageOutput::ResponseFrame(_) => {}
                ActiveStageOutput::GraphicsUpdate(_) => {
                    match buffer.replace(image.width(), image.height(), image.data()) {
                        Ok(()) => {
                            sampler.count_frame();
                            let _ = frames.send(buffer.snapshot());
                        }
                        Err(source) => warn!(error = %source, "帧尺寸与画面不符，丢弃该帧"),
                    }
                }
                ActiveStageOutput::DeactivateAll => {
                    debug!("收到 Deactivate All，执行重新激活");
                    match reactivate(
                        &mut reader,
                        &mut writer,
                        &activation_factory,
                        &mut image,
                        &mut stage,
                    )
                    .await
                    {
                        Ok((width, height)) => {
                            report(status, &host_id, SessionStatus::Connected { width, height })
                        }
                        Err(source) => {
                            return failed(SessionError::Protocol {
                                reason: source.to_string(),
                            });
                        }
                    }
                }
                ActiveStageOutput::Terminate(reason) => return terminated(&reason),
                ActiveStageOutput::PointerDefault
                | ActiveStageOutput::PointerHidden
                | ActiveStageOutput::PointerPosition { .. }
                | ActiveStageOutput::PointerBitmap(_) => {
                    // 连接时关掉了服务端指针绘制，指针由界面自己画。
                }
                ActiveStageOutput::MultitransportRequest(_) | ActiveStageOutput::AutoDetect(_) => {}
            }
        }
    }
}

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

/// 把输入 PDU 编码成待发送的帧。
fn send_input(
    stage: &mut ActiveStage,
    image: &mut DecodedImage,
    events: Vec<FastPathInputEvent>,
) -> Vec<ActiveStageOutput> {
    match stage.process_fastpath_input(image, &events) {
        Ok(outputs) => outputs,
        Err(source) => {
            warn!(error = %source, "输入编码失败");
            Vec::new()
        }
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

async fn write_all(
    writer: &mut Writer,
    outputs: &[ActiveStageOutput],
) -> Result<(), Box<dyn Error + Send + Sync>> {
    for output in outputs {
        if let ActiveStageOutput::ResponseFrame(frame) = output {
            writer.write_all(frame).await?;
        }
    }
    Ok(())
}

/// Deactivation-Reactivation Sequence：重新激活后桌面尺寸可能变了。
async fn reactivate(
    reader: &mut Reader,
    writer: &mut Writer,
    factory: &ConnectionActivationFactory,
    image: &mut DecodedImage,
    stage: &mut ActiveStage,
) -> Result<(u16, u16), Box<dyn Error + Send + Sync>> {
    let mut activation = factory.create();
    let mut buf = WriteBuf::new();
    loop {
        let written = single_sequence_step_read(reader, &mut activation, &mut buf)
            .await
            .map_err(|source| -> Box<dyn Error + Send + Sync> {
                Box::new(custom_err!("重新激活序列", source))
            })?;
        if !written.is_nothing() {
            let filled = buf.filled().to_vec();
            writer.write_all(&filled).await?;
        }
        if let ConnectionActivationState::Finalized {
            desktop_size,
            share_id,
            enable_server_pointer,
            pointer_software_rendering,
        } = activation.connection_activation_state()
        {
            *image =
                DecodedImage::new(PixelFormat::RgbA32, desktop_size.width, desktop_size.height);
            stage.set_fastpath_processor(
                ironrdp::session::fast_path::ProcessorBuilder {
                    io_channel_id: activation.io_channel_id(),
                    user_channel_id: activation.user_channel_id(),
                    share_id,
                    enable_server_pointer,
                    pointer_software_rendering,
                    bulk_decompressor: None,
                }
                .build(),
            );
            stage.set_share_id(share_id);
            stage.set_enable_server_pointer(enable_server_pointer);
            return Ok((desktop_size.width, desktop_size.height));
        }
    }
}
