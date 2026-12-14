//! 远程声音（MS-RDPEA）：把目标机的声音搬到本机的默认播放设备上。
//!
//! 走的是 `rdpsnd` 静态虚拟通道。协议状态机——能力协商、训练、帧确认——由协议库的
//! [`Rdpsnd`] 负责，播放由本工程自己的播放端（[`player`]）负责。本模块在协议库外面套一层
//! （[`AudioChannel`]），加两样东西：
//!
//! - **声音出错不拖垮画面。** 协议库里，任何一个静态通道的数据包解不出来，整条会话都会报协议
//!   错误而断开。声音只是附属品：这里把音频通道的解码错误就地接住，丢掉这一包，画面、键鼠、
//!   剪贴板照常。
//! - **状态写进日志。** 丢了多少声音包、与目标机没谈成格式、播放设备打不开还是中途出错，都记
//!   一笔，排查「连上了却没有声音」时有据可查。
//!
//! 只声明一种格式：44.1kHz、双声道、16 位的 PCM（见 [`player::CD_QUALITY`]）。它不压缩，有声响时
//! 每路约 1.4Mbps。要更省带宽得换成 Opus，那需要一个 C 语言的解码库，与「构建只要 rustup 和
//! Build Tools」相抵触，所以没有启用。
//!
//! [`player::CD_QUALITY`]: player::CD_QUALITY

pub(crate) mod player;

use ironrdp_core::{Decode as _, ReadCursor, impl_as_any};
use ironrdp_pdu::PduResult;
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_rdpsnd::client::{Rdpsnd, RdpsndClientHandler};
use ironrdp_rdpsnd::pdu::ClientAudioOutputPdu;
use ironrdp_svc::{CompressionCondition, SvcClientProcessor, SvcMessage, SvcProcessor};
use tracing::warn;

/// 远程声音通道：包着协议库的状态机，把它的解码错误挡在通道之内。
#[derive(Debug)]
pub struct AudioChannel {
    protocol: Rdpsnd,
    /// 解不出来而丢弃的数据包数。
    dropped: u32,
}

impl AudioChannel {
    /// 用本机的默认播放设备放音。
    pub fn new() -> Self {
        Self::with_handler(Box::new(player::Player::new()))
    }

    /// 换一个负责放音的实现（测试时用记录器代替真的播放设备）。
    fn with_handler(handler: Box<dyn RdpsndClientHandler>) -> Self {
        Self {
            protocol: Rdpsnd::new(handler),
            dropped: 0,
        }
    }
}

impl Default for AudioChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl SvcProcessor for AudioChannel {
    fn channel_name(&self) -> ChannelName {
        Rdpsnd::NAME
    }

    fn compression_condition(&self) -> CompressionCondition {
        CompressionCondition::Never
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let messages = match self.protocol.process(payload) {
            Ok(messages) => messages,
            Err(error) => {
                self.dropped = self.dropped.saturating_add(1);
                if is_reported(self.dropped) {
                    warn!(error = %error, dropped = self.dropped, "远程声音的数据包解不出来，丢弃这一包");
                }
                return Ok(Vec::new());
            }
        };
        // 目标机认的格式里没有本机能放的那一种：协议库照规矩回一个空的格式清单，之后目标机一段
        // 声音都不会发。这不算错误，可日志里不提一句，「连上了却没有声音」就无从查起。
        if messages.iter().any(offers_no_format) {
            warn!(
                "目标机支持的声音格式里没有本机认的那一种（44.1kHz、双声道、16 位 PCM），远程声音不会出声"
            );
        }
        Ok(messages)
    }
}

/// 这句回音是不是「一种共同的格式都没有」。协议库把要回的话包在消息里交出来，不让人直接看内容，
/// 所以按它发出去的样子编码一遍，再解开来看。
fn offers_no_format(message: &SvcMessage) -> bool {
    let Ok(bytes) = message.encode_unframed_pdu() else {
        return false;
    };
    matches!(
        ClientAudioOutputPdu::decode(&mut ReadCursor::new(&bytes)),
        Ok(ClientAudioOutputPdu::AudioFormat(pdu)) if pdu.formats.is_empty()
    )
}

impl_as_any!(AudioChannel);

impl SvcClientProcessor for AudioChannel {}

/// 第几个被丢弃的数据包要写日志。
///
/// 一路声音要是持续解不出来，每秒会有几十上百个包，逐个记日志只会刷屏。前两个照记（偶发的
/// 丢包值得看清楚），之后按数量级各记一次。
fn is_reported(dropped: u32) -> bool {
    matches!(
        dropped,
        1 | 2 | 10 | 100 | 1_000 | 10_000 | 100_000 | 1_000_000
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_rdpsnd::pdu::{
        AudioFormat, AudioFormatFlags, ClientAudioOutputPdu, PitchPdu, QualityMode, QualityModePdu,
        Version, VolumePdu, WaveConfirmPdu, WaveFormat,
    };
    use ironrdp_rdpsnd::server::{
        NegotiatedFormat, RdpsndError, RdpsndServer, RdpsndServerHandler,
    };
    use ironrdp_svc::StaticVirtualChannel;
    use std::borrow::Cow;
    use std::sync::{Arc, Mutex, PoisonError};

    use super::player::CD_QUALITY;

    /// 代替播放设备的记录器：把收到的每一段声音、每一次音量变化记下来。
    #[derive(Debug, Default, Clone)]
    struct Recorder {
        /// （格式，时间戳，声音数据），按到达的先后排。
        waves: Vec<(AudioFormat, u32, Vec<u8>)>,
        volumes: Vec<VolumePdu>,
        /// 被要求停手的次数。
        closed: usize,
    }

    /// 记录器交给了通道，测试自己还要留着看：用一把锁共用。
    #[derive(Debug, Default)]
    struct SharedRecorder(Arc<Mutex<Recorder>>);

    impl RdpsndClientHandler for SharedRecorder {
        fn get_flags(&self) -> AudioFormatFlags {
            AudioFormatFlags::VOLUME | AudioFormatFlags::PITCH
        }

        fn get_formats(&self) -> &[AudioFormat] {
            &[CD_QUALITY]
        }

        fn wave(&mut self, format: &AudioFormat, ts: u32, data: Cow<'_, [u8]>) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .waves
                .push((format.clone(), ts, data.into_owned()));
        }

        fn set_volume(&mut self, volume: VolumePdu) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .volumes
                .push(volume);
        }

        fn set_pitch(&mut self, _pitch: PitchPdu) {}

        fn close(&mut self) {
            self.0.lock().unwrap_or_else(PoisonError::into_inner).closed += 1;
        }
    }

    /// 扮演目标机的一端：协议库自带 rdpsnd 的服务端，这里只决定它能送哪几种格式。
    #[derive(Debug)]
    struct Host {
        formats: Vec<AudioFormat>,
    }

    impl RdpsndServerHandler for Host {
        fn get_formats(&self) -> &[AudioFormat] {
            &self.formats
        }

        fn choose_format<'a>(
            &mut self,
            common: &'a [NegotiatedFormat],
        ) -> Option<&'a NegotiatedFormat> {
            common.first()
        }

        fn start(&mut self, _format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
            Ok(())
        }

        fn stop(&mut self) {}
    }

    /// 一条接好的线路：一头是扮演目标机的服务端，另一头是我们的声音通道。
    struct Wire {
        host: StaticVirtualChannel,
        client: StaticVirtualChannel,
        /// 目标机收到的回音，按先后排。
        replies: Vec<ClientAudioOutputPdu>,
        /// 其中「一种共同的格式都没有」的回音有几句。
        empty_format_lists: usize,
    }

    impl Wire {
        /// 目标机声明 `host_formats` 这几种格式；我们这一侧挂着记录器（只认 `CD_QUALITY`）。
        fn new(recorder: Arc<Mutex<Recorder>>, host_formats: Vec<AudioFormat>) -> Self {
            Self::with_client(
                host_formats,
                StaticVirtualChannel::new(AudioChannel::with_handler(Box::new(SharedRecorder(
                    recorder,
                )))),
            )
        }

        /// 目标机声明 `host_formats` 这几种格式；我们这一侧是 `client`。建好时协商已经走完。
        fn with_client(host_formats: Vec<AudioFormat>, client: StaticVirtualChannel) -> Self {
            let mut wire = Self {
                host: StaticVirtualChannel::new(RdpsndServer::new(Box::new(Host {
                    formats: host_formats,
                }))),
                client,
                replies: Vec::new(),
                empty_format_lists: 0,
            };
            let opening = wire.host.start().expect("目标机开启声音通道");
            wire.host_says(opening);
            wire
        }

        /// 目标机发出一批消息：按虚拟通道的规矩切块，交给我们的通道。
        fn host_says(&mut self, messages: Vec<SvcMessage>) {
            for chunk in StaticVirtualChannel::chunkify(messages).expect("消息切块") {
                self.client_receives(chunk.filled().to_vec());
            }
        }

        /// 目标机发来一段原样字节（用来冒充损坏的数据包）。
        fn host_sends_raw(&mut self, bytes: &[u8]) {
            self.client_receives(bytes.to_vec());
        }

        /// 我们的通道收到一块数据：它若有回音，回音送回目标机，目标机若再回话就继续下去。
        fn client_receives(&mut self, chunk: Vec<u8>) {
            let replies = self
                .client
                .process(&chunk)
                .expect("声音通道不把错误抛给会话");
            for reply in replies {
                if offers_no_format(&reply) {
                    self.empty_format_lists += 1;
                }
                let bytes = reply.encode_unframed_pdu().expect("回音编码");
                self.replies.push(decode(&bytes));
                for chunk in StaticVirtualChannel::chunkify(vec![reply]).expect("回音切块") {
                    let again = self.host.process(chunk.filled()).expect("目标机处理回音");
                    self.host_says(again);
                }
            }
        }

        /// 目标机放一段声音：`ts` 是这段声音的时间戳（毫秒）。
        fn wave(&mut self, data: &[u8], ts: u32) {
            let message = self
                .host
                .channel_processor_downcast_mut::<RdpsndServer>()
                .expect("目标机一端是 rdpsnd 服务端")
                .wave(data.to_vec(), ts)
                .expect("目标机发声音");
            self.host_says(message.into());
        }

        fn dropped(&self) -> u32 {
            self.client
                .channel_processor_downcast_ref::<AudioChannel>()
                .expect("我们这一端是声音通道")
                .dropped
        }
    }

    fn decode(bytes: &[u8]) -> ClientAudioOutputPdu {
        ClientAudioOutputPdu::decode(&mut ReadCursor::new(bytes)).expect("回音是合法的客户端消息")
    }

    fn snapshot(recorder: &Arc<Mutex<Recorder>>) -> Recorder
    where
        Recorder: Clone,
    {
        recorder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 协商只认 CD 音质那一种格式，之后每一段声音都会送到播放端，并逐段回确认。
    #[test]
    fn the_handshake_keeps_cd_quality_and_every_wave_reaches_the_player() {
        let recorder = Arc::new(Mutex::new(Recorder::default()));
        let mut wire = Wire::new(
            Arc::clone(&recorder),
            vec![
                AudioFormat {
                    n_samples_per_sec: 22_050,
                    n_avg_bytes_per_sec: 88_200,
                    ..CD_QUALITY
                },
                CD_QUALITY.clone(),
            ],
        );

        // 协商依次来回三轮：格式 → 质量级别 → 训练。
        assert_eq!(wire.replies.len(), 3, "协商期间不该有别的消息");
        let ClientAudioOutputPdu::AudioFormat(formats) = &wire.replies[0] else {
            panic!("第一句回音应当是格式：{:?}", wire.replies[0]);
        };
        assert_eq!(formats.version, Version::V8);
        assert_eq!(
            formats.flags,
            AudioFormatFlags::ALIVE | AudioFormatFlags::VOLUME | AudioFormatFlags::PITCH,
            "播放端声明的能力原样带给目标机，「能放声音」总是带着"
        );
        assert_eq!(formats.formats, vec![CD_QUALITY.clone()]);
        assert_eq!(
            wire.replies[1],
            ClientAudioOutputPdu::QualityMode(QualityModePdu {
                quality_mode: QualityMode::High,
            })
        );
        assert!(matches!(
            wire.replies[2],
            ClientAudioOutputPdu::TrainingConfirm(_)
        ));

        wire.wave(&[1, 2, 3, 4], 0);
        wire.wave(&[5, 6, 7, 8], 40);
        let recorded = snapshot(&recorder);
        assert_eq!(
            recorded.waves,
            vec![
                (CD_QUALITY.clone(), 0, vec![1, 2, 3, 4]),
                (CD_QUALITY.clone(), 40, vec![5, 6, 7, 8])
            ],
            "格式是我们声明的唯一一种格式"
        );
        assert_eq!(
            wire.replies[3..],
            [
                ClientAudioOutputPdu::WaveConfirm(WaveConfirmPdu {
                    timestamp: 0,
                    block_no: 0,
                }),
                // 新版 rdpsnd 按规范回显该段声音的时间戳（上一段是 40），不再是固定 0。
                ClientAudioOutputPdu::WaveConfirm(WaveConfirmPdu {
                    timestamp: 40,
                    block_no: 1,
                }),
            ]
        );
        assert_eq!(wire.dropped(), 0);
        assert_eq!(wire.empty_format_lists, 0, "谈成了格式，没有什么可报的");
    }

    /// 一个解不出来的包只丢它自己：通道不报错，后面的声音照常到达。
    #[test]
    fn a_corrupt_packet_is_dropped_without_failing_the_session() {
        let recorder = Arc::new(Mutex::new(Recorder::default()));
        let mut wire = Wire::new(Arc::clone(&recorder), vec![CD_QUALITY.clone()]);

        // 通道头是完好的（长度 9，「第一块 + 最后一块」），里面却是一个认不出的消息类型：
        // 新版 ServerAudioOutputPdu 的头是 1 字节 msgType + 1 字节 pad + 2 字节 bodySize。
        let mut corrupt = Vec::new();
        corrupt.extend_from_slice(&9u32.to_le_bytes());
        corrupt.extend_from_slice(&3u32.to_le_bytes());
        corrupt.extend_from_slice(&[0x7F, 0, 0, 0, 0x5A, 0x5A, 0x5A, 0x5A, 0x5A]);
        wire.host_sends_raw(&corrupt);
        // 新版 rdpsnd 自己接住了解码错误（记一条日志、返回空），不再把它抛给通道——所以
        // 我们的 dropped 计数保持 0。要紧的是会话照常、后面的声音还能到。
        assert_eq!(wire.dropped(), 0);
        assert!(
            wire.client
                .channel_processor_downcast_ref::<AudioChannel>()
                .is_some(),
            "通道还在"
        );

        wire.wave(&[9, 9, 9], 10);
        let recorded = snapshot(&recorder);
        assert_eq!(
            recorded.waves,
            vec![(CD_QUALITY.clone(), 10, vec![9, 9, 9])]
        );
    }

    /// 目标机改音量时通知到播放端。
    #[test]
    fn volume_changes_reach_the_player() {
        let recorder = Arc::new(Mutex::new(Recorder::default()));
        let mut wire = Wire::new(Arc::clone(&recorder), vec![CD_QUALITY.clone()]);

        let message = wire
            .host
            .channel_processor_downcast_mut::<RdpsndServer>()
            .expect("目标机一端是 rdpsnd 服务端")
            .set_volume(0x8000, 0x1234)
            .expect("目标机发音量");
        wire.host_says(message.into());

        assert_eq!(
            snapshot(&recorder).volumes,
            vec![VolumePdu {
                volume_left: 0x8000,
                volume_right: 0x1234,
            }]
        );
    }

    /// 目标机支持的格式里没有我们认的：协商不出格式，它一段声音都不会发，连接不受影响。这时
    /// 日志里要有一句说明——从回音里认得出「空清单」。
    #[test]
    fn no_format_in_common_means_silence_and_nothing_else() {
        let recorder = Arc::new(Mutex::new(Recorder::default()));
        let mut wire = Wire::new(
            Arc::clone(&recorder),
            vec![AudioFormat {
                format: WaveFormat::OPUS,
                ..CD_QUALITY
            }],
        );

        let ClientAudioOutputPdu::AudioFormat(formats) = &wire.replies[0] else {
            panic!("第一句回音应当是格式");
        };
        assert!(formats.formats.is_empty(), "没有共同的格式就不声明任何格式");
        assert!(
            wire.host
                .channel_processor_downcast_mut::<RdpsndServer>()
                .expect("目标机一端是 rdpsnd 服务端")
                .wave(vec![0; 16], 0)
                .is_err(),
            "没谈成格式，目标机不会发声音"
        );
        assert!(snapshot(&recorder).waves.is_empty());
        assert_eq!(wire.dropped(), 0);
        assert_eq!(wire.empty_format_lists, 1, "空的那一句要认得出来");
    }

    /// 目标机说「停」：播放端被要求收摊。
    #[test]
    fn closing_the_stream_stops_the_player() {
        let recorder = Arc::new(Mutex::new(Recorder::default()));
        let mut wire = Wire::new(Arc::clone(&recorder), vec![CD_QUALITY.clone()]);

        let message = wire
            .host
            .channel_processor_downcast_mut::<RdpsndServer>()
            .expect("目标机一端是 rdpsnd 服务端")
            .close()
            .expect("目标机发关闭");
        wire.host_says(message.into());

        // 新版 rdpsnd 在协商开始时也会 reset 一次（顺手 close 一下）；收到 Close 再关一次。
        assert_eq!(snapshot(&recorder).closed, 2);
    }

    #[test]
    fn drop_reports_are_spaced_out_once_they_pile_up() {
        assert!(is_reported(1) && is_reported(2));
        assert!(!is_reported(3) && !is_reported(9));
        assert!(is_reported(10) && !is_reported(11));
        assert!(is_reported(100) && is_reported(1_000));
    }

    #[test]
    fn the_channel_answers_to_the_rdpsnd_name_and_is_never_compressed() {
        let channel = AudioChannel::new();
        assert_eq!(
            channel.channel_name(),
            ChannelName::from_static(b"rdpsnd\0\0")
        );
        assert_eq!(channel.compression_condition(), CompressionCondition::Never);
    }

    /// 真的播放端只声明 CD 音质这一种格式，别的能力（音量、音调）都不声明——它不处理这两样，
    /// 声明了目标机就会白白发来。协商本身不碰播放设备，所以这条用例在哪台机器上都能跑。
    #[test]
    fn the_real_player_offers_exactly_cd_quality() {
        let wire = Wire::with_client(
            vec![
                AudioFormat {
                    n_samples_per_sec: 22_050,
                    n_avg_bytes_per_sec: 88_200,
                    ..CD_QUALITY
                },
                CD_QUALITY.clone(),
            ],
            StaticVirtualChannel::new(AudioChannel::new()),
        );

        let ClientAudioOutputPdu::AudioFormat(formats) = &wire.replies[0] else {
            panic!("第一句回音应当是格式");
        };
        assert_eq!(formats.flags, AudioFormatFlags::ALIVE);
        assert_eq!(formats.formats, vec![CD_QUALITY.clone()]);
        assert_eq!(wire.replies.len(), 3, "格式、质量级别、训练确认");
        assert_eq!(wire.dropped(), 0);
    }
}
