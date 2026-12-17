use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub enum DisplayMode {
    #[default]
    Dynamic,
    Fit,
    Scroll,
}

/// 未知取值回退为 Fit（与现有 C# 的 Normalize 行为一致）；字段缺失 / 显式 `null` 时
/// 走 `#[serde(default)]` 与 [`de_display_mode`]，均回退为 `Dynamic`。
impl<'de> Deserialize<'de> for DisplayMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Ok(match text.as_str() {
            "Dynamic" => DisplayMode::Dynamic,
            "Scroll" => DisplayMode::Scroll,
            _ => DisplayMode::Fit,
        })
    }
}

/// 画质档位：决定连接时的颜色深度、桌面特效与是否允许有损压缩。
///
/// 缺失、`null` 或认不出的取值都回退为 `Auto`——配置文件可能被手改过，也可能来自别的版本。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub enum PictureQuality {
    /// 流畅：16 位色，允许有损压缩，关闭全部桌面特效。
    Smooth,
    /// 高清：24 位色，关闭桌面特效。
    High,
    /// 超清：32 位色，关闭桌面特效。
    Ultra,
    /// 原画：32 位色，桌面特效全部保留。
    Original,
    /// 自动：连接时按到目标机的往返延迟选档。
    #[default]
    Auto,
}

impl<'de> Deserialize<'de> for PictureQuality {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Option::<String>::deserialize(deserializer)? {
            None => Self::default(),
            Some(text) => match text.as_str() {
                "Smooth" => Self::Smooth,
                "High" => Self::High,
                "Ultra" => Self::Ultra,
                "Original" => Self::Original,
                "Auto" => Self::Auto,
                _ => Self::default(),
            },
        })
    }
}

impl PictureQuality {
    /// 设置窗口里的全部档位，按从低到高排列，最后是「自动」。
    pub const ALL: [Self; 5] = [
        Self::Smooth,
        Self::High,
        Self::Ultra,
        Self::Original,
        Self::Auto,
    ];

    /// 设置窗口里显示的名字。
    pub fn label(self) -> &'static str {
        match self {
            Self::Smooth => "流畅",
            Self::High => "高清",
            Self::Ultra => "超清",
            Self::Original => "原画",
            Self::Auto => "自动",
        }
    }
}

/// 界面绘制用的渲染后端。
///
/// 只列 Windows 桌面上真正能跑的三个（wgpu 另有 Metal 与 BrowserWebGpu，分别只在
/// macOS 与网页上可用，列出来也选不了）。默认 Vulkan：实测带虚拟显示适配器、处于远程
/// 会话的机器上，DX12 后端空闲时会持续重绘、占用大量处理器，Vulkan 不会。
/// 但这不是普适结论——换台机器可能反过来，所以留给使用者按实际表现选。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub enum RenderBackend {
    #[default]
    Vulkan,
    Dx12,
    /// OpenGL（经 ANGLE）。wgpu 对它是二等支持、实验性，留作前两个都不行时的退路。
    Gl,
}

impl<'de> Deserialize<'de> for RenderBackend {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Option::<String>::deserialize(deserializer)? {
            None => Self::default(),
            Some(text) => match text.as_str() {
                "Vulkan" => Self::Vulkan,
                "Dx12" => Self::Dx12,
                "Gl" => Self::Gl,
                _ => Self::default(),
            },
        })
    }
}

impl RenderBackend {
    /// 设置窗口里的全部选项，按推荐程度排列。
    pub const ALL: [Self; 3] = [Self::Vulkan, Self::Dx12, Self::Gl];

    /// 选项在设置窗口里显示的名字。
    pub fn label(self) -> &'static str {
        match self {
            Self::Vulkan => "Vulkan",
            Self::Dx12 => "DirectX 12",
            Self::Gl => "OpenGL（实验性）",
        }
    }
}

/// 图形管线（MS-RDPEGFX）要服务端用哪种 H.264 编码——也就是客户端解码器交什么形式。
///
/// 这直接决定读回量：AVC444 每个画面是**两个** 4:2:0 视图（主 + 色度），AVC420 只有一个。
/// 读回（显卡表面 → 内存）是硬解里最贵的一步，1080p 一帧实测 7–10ms，AVC420 能省一半。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub enum GraphicsCodec {
    /// AVC444：两路 H.264 合成 4:4:4。**Windows 的 RDP 服务端只在客户端宣告它时才启用
    /// H.264 硬件编码**，所以这是默认档。
    #[default]
    Avc444,
    /// AVC420：单路 H.264、4:2:0。读回量减半，但 Windows 10 服务端多半仍会退回
    /// ClearCodec（不给 H.264），只有别的服务端（Windows Server、xrdp 等）才吃这一档。
    Avc420,
}

impl<'de> Deserialize<'de> for GraphicsCodec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Option::<String>::deserialize(deserializer)? {
            None => Self::default(),
            Some(text) => match text.as_str() {
                "Avc444" => Self::Avc444,
                "Avc420" => Self::Avc420,
                _ => Self::default(),
            },
        })
    }
}

impl GraphicsCodec {
    /// 设置窗口里的全部选项，按推荐程度排列。
    pub const ALL: [Self; 2] = [Self::Avc444, Self::Avc420];

    /// 选项在设置窗口里显示的名字。
    pub fn label(self) -> &'static str {
        match self {
            Self::Avc444 => "AVC444（硬件编码，画质最好）",
            Self::Avc420 => "AVC420（读回省一半）",
        }
    }
}

/// 画面刷新率的上限。
///
/// 这是上限而不是目标：远端画面只在有变化时才更新，上限高于服务端实际出帧率时不会让画面更快。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub enum RefreshRate {
    Hz30,
    Hz60,
    Hz144,
    Hz240,
    Hz360,
    /// 不设上限，画面一到就刷新。
    #[default]
    Auto,
}

impl<'de> Deserialize<'de> for RefreshRate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Option::<String>::deserialize(deserializer)? {
            None => Self::default(),
            Some(text) => match text.as_str() {
                "Hz30" => Self::Hz30,
                "Hz60" => Self::Hz60,
                "Hz144" => Self::Hz144,
                "Hz240" => Self::Hz240,
                "Hz360" => Self::Hz360,
                "Auto" => Self::Auto,
                _ => Self::default(),
            },
        })
    }
}

impl RefreshRate {
    /// 设置窗口里的全部档位，按从低到高排列，最后是「自动」。
    pub const ALL: [Self; 6] = [
        Self::Hz30,
        Self::Hz60,
        Self::Hz144,
        Self::Hz240,
        Self::Hz360,
        Self::Auto,
    ];

    /// 档位对应的赫兹数；「自动」没有上限，返回 `None`。
    pub fn hertz(self) -> Option<u32> {
        match self {
            Self::Hz30 => Some(30),
            Self::Hz60 => Some(60),
            Self::Hz144 => Some(144),
            Self::Hz240 => Some(240),
            Self::Hz360 => Some(360),
            Self::Auto => None,
        }
    }

    /// 设置窗口里显示的名字。
    pub fn label(self) -> &'static str {
        match self {
            Self::Hz30 => "30Hz",
            Self::Hz60 => "60Hz",
            Self::Hz144 => "144Hz",
            Self::Hz240 => "240Hz",
            Self::Hz360 => "360Hz",
            Self::Auto => "自动",
        }
    }
}

fn default_port() -> u32 {
    3389
}
fn default_desktop_width() -> u32 {
    1920
}
fn default_desktop_height() -> u32 {
    1080
}
fn default_color_depth() -> u32 {
    32
}
fn default_columns() -> u32 {
    4
}
fn default_aspect_ratio() -> String {
    "16:9".to_string()
}
fn default_window_width() -> u32 {
    1520
}
fn default_window_height() -> u32 {
    920
}
fn default_true() -> bool {
    true
}
fn default_sidebar_width() -> u32 {
    292
}
fn default_hardware_decode_limit() -> u32 {
    10
}
fn default_bandwidth_unit() -> String {
    BANDWIDTH_UNIT_MBPS.to_string()
}
/// 可选带宽单位：Mbps（网络工具的惯例，默认）。
pub const BANDWIDTH_UNIT_MBPS: &str = "Mbps";
/// 可选带宽单位：MB/s（和文件传输速度同一把尺子）。
pub const BANDWIDTH_UNIT_MB_PER_SEC: &str = "MB/s";

/// 把显式 `null` 当作「字段缺失」处理（回退到 `T::default()`）。
///
/// `#[serde(default)]` 只覆盖键缺失，不覆盖显式 `null`；现有 C# 写出的 data.json 可能含 null
/// （C# 加载器会容错并在 Normalize 中修复），若这里直接报错，用户会丢失整份配置。
fn de_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// 同 [`de_null_default`]，但 null 回退到该字段自己的默认值函数，
/// 保证「显式 null」与「键缺失」行为完全一致。
macro_rules! null_tolerant_with_default {
    ($name:ident, $ty:ty, $fallback:expr) => {
        fn $name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<$ty, D::Error> {
            Ok(Option::<$ty>::deserialize(deserializer)?.unwrap_or_else($fallback))
        }
    };
}

null_tolerant_with_default!(de_null_port, u32, default_port);
null_tolerant_with_default!(de_null_desktop_width, u32, default_desktop_width);
null_tolerant_with_default!(de_null_desktop_height, u32, default_desktop_height);
null_tolerant_with_default!(de_null_color_depth, u32, default_color_depth);
null_tolerant_with_default!(de_null_columns, u32, default_columns);
null_tolerant_with_default!(de_null_aspect_ratio, String, default_aspect_ratio);
null_tolerant_with_default!(de_null_window_width, u32, default_window_width);
null_tolerant_with_default!(de_null_window_height, u32, default_window_height);
null_tolerant_with_default!(de_null_true, bool, default_true);
null_tolerant_with_default!(de_null_sidebar_width, u32, default_sidebar_width);
null_tolerant_with_default!(de_null_bandwidth_unit, String, default_bandwidth_unit);
null_tolerant_with_default!(
    de_null_hardware_decode_limit,
    u32,
    default_hardware_decode_limit
);

/// `DisplayMode`：缺失 / `null` → `Dynamic`；未知字符串 → `Fit`（与 C# Normalize 一致）。
fn de_display_mode<'de, D: Deserializer<'de>>(deserializer: D) -> Result<DisplayMode, D::Error> {
    Ok(match Option::<String>::deserialize(deserializer)? {
        None => DisplayMode::Dynamic,
        Some(text) => match text.as_str() {
            "Dynamic" => DisplayMode::Dynamic,
            "Scroll" => DisplayMode::Scroll,
            _ => DisplayMode::Fit,
        },
    })
}

/// `Profiles`：整个数组为 `null` 时回退为空列表；数组内的 `null` 元素直接丢弃
/// （与 C# 加载器 `if (profile == null) continue;` 一致）。
fn de_profiles<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<RdpProfile>, D::Error> {
    Ok(
        Option::<Vec<Option<RdpProfile>>>::deserialize(deserializer)?
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .collect(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RdpProfile {
    #[serde(default, deserialize_with = "de_null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub host: String,
    #[serde(default = "default_port", deserialize_with = "de_null_port")]
    pub port: u32,
    #[serde(default, deserialize_with = "de_null_default")]
    pub username: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub encrypted_password: String,
    #[serde(default, deserialize_with = "de_display_mode")]
    pub display_mode: DisplayMode,
    #[serde(
        default = "default_desktop_width",
        deserialize_with = "de_null_desktop_width"
    )]
    pub desktop_width: u32,
    #[serde(
        default = "default_desktop_height",
        deserialize_with = "de_null_desktop_height"
    )]
    pub desktop_height: u32,
    #[serde(
        default = "default_color_depth",
        deserialize_with = "de_null_color_depth"
    )]
    pub color_depth: u32,
    #[serde(default, deserialize_with = "de_null_default")]
    pub show_connection_bar: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub start_focused: bool,
    #[serde(skip)]
    pub password: String,
    #[serde(skip)]
    pub password_unavailable: bool,
}

impl Default for RdpProfile {
    fn default() -> Self {
        RdpProfile {
            id: RdpProfile::new_id(),
            name: String::new(),
            host: String::new(),
            port: default_port(),
            username: String::new(),
            encrypted_password: String::new(),
            display_mode: DisplayMode::default(),
            desktop_width: default_desktop_width(),
            desktop_height: default_desktop_height(),
            color_depth: default_color_depth(),
            show_connection_bar: false,
            start_focused: false,
            password: String::new(),
            password_unavailable: false,
        }
    }
}

impl RdpProfile {
    /// 32 位十六进制 ID（与现有 Guid "N" 格式一致）。
    pub fn new_id() -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    pub fn normalize(&mut self) {
        if self.id.trim().is_empty() {
            self.id = RdpProfile::new_id();
        }
        if !(1..=65535).contains(&self.port) {
            self.port = default_port();
        }
        if !(640..=7680).contains(&self.desktop_width) {
            self.desktop_width = default_desktop_width();
        }
        if !(480..=4320).contains(&self.desktop_height) {
            self.desktop_height = default_desktop_height();
        }
        if !matches!(self.color_depth, 16 | 24 | 32) {
            self.color_depth = default_color_depth();
        }
    }

    pub fn duplicate_key(&self) -> String {
        format!(
            "{}|{}|{}",
            self.host.trim().to_lowercase(),
            self.port,
            self.username.trim().to_lowercase()
        )
    }

    pub fn endpoint(&self) -> String {
        if self.port == default_port() {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub fn display_name(&self) -> String {
        if self.name.trim().is_empty() {
            self.host.clone()
        } else {
            self.name.clone()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct AppSettings {
    #[serde(default = "default_columns", deserialize_with = "de_null_columns")]
    pub columns: u32,
    #[serde(
        default = "default_aspect_ratio",
        deserialize_with = "de_null_aspect_ratio"
    )]
    pub aspect_ratio: String,
    #[serde(
        default = "default_window_width",
        deserialize_with = "de_null_window_width"
    )]
    pub window_width: u32,
    #[serde(
        default = "default_window_height",
        deserialize_with = "de_null_window_height"
    )]
    pub window_height: u32,
    #[serde(default, deserialize_with = "de_null_default")]
    pub window_maximized: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub auto_connect_on_startup: bool,
    #[serde(default = "default_true", deserialize_with = "de_null_true")]
    pub accept_certificate_warnings: bool,
    #[serde(
        default = "default_sidebar_width",
        deserialize_with = "de_null_sidebar_width"
    )]
    pub sidebar_width: u32,
    #[serde(default, deserialize_with = "de_null_default")]
    pub sidebar_hidden: bool,
    #[serde(default = "default_true", deserialize_with = "de_null_true")]
    pub low_bandwidth_mode: bool,
    #[serde(default, deserialize_with = "de_null_default")]
    pub auto_reconnect: bool,
    #[serde(default = "default_true", deserialize_with = "de_null_true")]
    pub bitmap_cache: bool,
    /// 屏幕墙上带宽指标的显示单位："Mbps"（默认）或 "MB/s"。
    #[serde(
        default = "default_bandwidth_unit",
        deserialize_with = "de_null_bandwidth_unit"
    )]
    pub bandwidth_unit: String,
    /// 画质档位：连接时的颜色深度、桌面特效与是否允许有损压缩。
    #[serde(default, deserialize_with = "de_null_default")]
    pub picture_quality: PictureQuality,
    /// 画面刷新率的上限；「自动」不设上限。
    #[serde(default, deserialize_with = "de_null_default")]
    pub refresh_rate: RefreshRate,
    /// 是否固定帧率：各路画面按所选刷新率同一步调出帧，而不是一到就出。
    /// 刷新率为「自动」时没有节拍可固定，这个开关不生效。
    #[serde(default, deserialize_with = "de_null_default")]
    pub fixed_frame_rate: bool,
    /// 是否开启硬件加速（界面绘制交给显卡）。关闭后改用软件渲染，重启程序后生效。
    #[serde(default = "default_true", deserialize_with = "de_null_true")]
    pub hardware_acceleration: bool,
    /// 界面绘制用的渲染后端。改动后重启程序才生效。
    #[serde(default, deserialize_with = "de_null_default")]
    pub render_backend: RenderBackend,
    /// 是否把远程主机的声音搬到本机播放（MS-RDPEA，rdpsnd 通道）。改动后重连才生效。
    #[serde(default = "default_true", deserialize_with = "de_null_true")]
    pub audio_playback: bool,
    /// 是否向服务端要图形管线（MS-RDPEGFX）动态通道。开着时服务端改用显卡编码 H.264，
    /// 本机用显卡解码；关掉即回到一期的传统位图路径。改动后重连才生效。
    #[serde(default = "default_true", deserialize_with = "de_null_true")]
    pub graphics_pipeline: bool,
    /// 同时最多允许几路会话占用显卡硬解。超出的那一路不宣告 AVC，服务端退回 ClearCodec / progressive
    /// （由本机软件解码）；本工程不做 H.264 软解，限住名额才不会把显卡拖垮。
    #[serde(
        default = "default_hardware_decode_limit",
        deserialize_with = "de_null_hardware_decode_limit"
    )]
    pub hardware_decode_limit: u32,
    /// 图形管线要服务端用哪种 H.264 编码（决定解码器交 YUV 平面还是 RGBA，也决定读回量）。
    /// 改动后重连才生效。
    #[serde(default, deserialize_with = "de_null_default")]
    pub graphics_codec: GraphicsCodec,
    /// 低延迟显示：关闭垂直同步，并把界面重绘的合并窗口从 16ms 收到 8ms。
    /// 画面最多能早一个刷新周期（60Hz 下约 16.7ms）上屏，代价是可能出现撕裂。重启程序生效。
    #[serde(default, deserialize_with = "de_null_default")]
    pub low_latency_display: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        AppSettings {
            columns: default_columns(),
            aspect_ratio: default_aspect_ratio(),
            window_width: default_window_width(),
            window_height: default_window_height(),
            window_maximized: false,
            auto_connect_on_startup: false,
            accept_certificate_warnings: true,
            sidebar_width: default_sidebar_width(),
            sidebar_hidden: false,
            low_bandwidth_mode: true,
            auto_reconnect: false,
            bitmap_cache: true,
            bandwidth_unit: default_bandwidth_unit(),
            picture_quality: PictureQuality::default(),
            refresh_rate: RefreshRate::default(),
            fixed_frame_rate: false,
            hardware_acceleration: true,
            render_backend: RenderBackend::Vulkan,
            audio_playback: true,
            graphics_pipeline: true,
            hardware_decode_limit: default_hardware_decode_limit(),
            graphics_codec: GraphicsCodec::default(),
            low_latency_display: false,
        }
    }
}

impl AppSettings {
    pub fn normalize(&mut self) {
        self.columns = self.columns.clamp(1, 20);
        if self.aspect_ratio != "16:9" && self.aspect_ratio != "4:3" {
            self.aspect_ratio = default_aspect_ratio();
        }
        if self.bandwidth_unit != BANDWIDTH_UNIT_MBPS
            && self.bandwidth_unit != BANDWIDTH_UNIT_MB_PER_SEC
        {
            self.bandwidth_unit = default_bandwidth_unit();
        }
        if self.window_width < 1000 {
            self.window_width = default_window_width();
        }
        if self.window_height < 650 {
            self.window_height = default_window_height();
        }
        if !(200..=600).contains(&self.sidebar_width) {
            self.sidebar_width = default_sidebar_width();
        }
        self.hardware_decode_limit = self.hardware_decode_limit.clamp(1, 32);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct AppData {
    #[serde(default, deserialize_with = "de_profiles")]
    pub profiles: Vec<RdpProfile>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub settings: AppSettings,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> RdpProfile {
        RdpProfile {
            id: "abc".into(),
            name: String::new(),
            host: "192.168.1.10".into(),
            port: 3389,
            username: "administrator".into(),
            encrypted_password: String::new(),
            display_mode: DisplayMode::Dynamic,
            desktop_width: 1920,
            desktop_height: 1080,
            color_depth: 32,
            show_connection_bar: false,
            start_focused: false,
            password: String::new(),
            password_unavailable: false,
        }
    }

    #[test]
    fn normalize_fixes_out_of_range_values() {
        let mut p = profile();
        p.port = 0;
        p.desktop_width = 100;
        p.desktop_height = 9000;
        p.color_depth = 15;
        p.display_mode = DisplayMode::Scroll;
        p.normalize();
        assert_eq!(p.port, 3389);
        assert_eq!(p.desktop_width, 1920);
        assert_eq!(p.desktop_height, 1080);
        assert_eq!(p.color_depth, 32);
        assert_eq!(p.display_mode, DisplayMode::Scroll);
    }

    #[test]
    fn duplicate_key_is_case_insensitive_and_trimmed() {
        let mut a = profile();
        a.host = "  HOST.local ".into();
        a.username = " Admin ".into();
        let mut b = profile();
        b.host = "host.local".into();
        b.username = "admin".into();
        assert_eq!(a.duplicate_key(), b.duplicate_key());
    }

    #[test]
    fn endpoint_hides_default_port() {
        let mut p = profile();
        assert_eq!(p.endpoint(), "192.168.1.10");
        p.port = 3390;
        assert_eq!(p.endpoint(), "192.168.1.10:3390");
    }

    #[test]
    fn settings_normalize_clamps() {
        let mut s = AppSettings {
            columns: 0,
            aspect_ratio: "21:9".into(),
            window_width: 100,
            sidebar_width: 5000,
            ..AppSettings::default()
        };
        s.normalize();
        assert_eq!(s.columns, 1);
        assert_eq!(s.aspect_ratio, "16:9");
        assert_eq!(s.window_width, 1520);
        assert_eq!(s.sidebar_width, 292);
    }

    #[test]
    fn bandwidth_unit_normalizes_to_known_choices() {
        // 未知单位（手改配置、旧版本写花的样子）回默认 Mbps；两个合法值原样保留。
        let mut s = AppSettings {
            bandwidth_unit: "Kbps".into(),
            ..AppSettings::default()
        };
        s.normalize();
        assert_eq!(s.bandwidth_unit, BANDWIDTH_UNIT_MBPS);
        s.bandwidth_unit = BANDWIDTH_UNIT_MB_PER_SEC.into();
        s.normalize();
        assert_eq!(s.bandwidth_unit, BANDWIDTH_UNIT_MB_PER_SEC);
        s.bandwidth_unit = BANDWIDTH_UNIT_MBPS.into();
        s.normalize();
        assert_eq!(s.bandwidth_unit, BANDWIDTH_UNIT_MBPS);
    }

    #[test]
    fn json_uses_pascal_case_keys() {
        let data = AppData {
            profiles: vec![profile()],
            ..AppData::default()
        };
        let text = serde_json::to_string(&data).unwrap();
        assert!(text.contains("\"Profiles\""));
        assert!(text.contains("\"Settings\""));
        assert!(text.contains("\"EncryptedPassword\""));
        assert!(text.contains("\"SidebarWidth\""));

        // 逐键断言全部 32 个持久化键名（用解析后的 JSON 键集合，避免被子串误匹配）。
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        let keys = |v: &serde_json::Value| -> Vec<String> {
            let mut ks: Vec<String> = v
                .as_object()
                .expect("应为 JSON 对象")
                .keys()
                .cloned()
                .collect();
            ks.sort();
            ks
        };

        assert_eq!(keys(&value), vec!["Profiles", "Settings"]);

        let expected_profile_keys = vec![
            "ColorDepth",
            "DesktopHeight",
            "DesktopWidth",
            "DisplayMode",
            "EncryptedPassword",
            "Host",
            "Id",
            "Name",
            "Port",
            "ShowConnectionBar",
            "StartFocused",
            "Username",
        ];
        assert_eq!(keys(&value["Profiles"][0]), expected_profile_keys);

        let expected_settings_keys = vec![
            "AcceptCertificateWarnings",
            "AspectRatio",
            "AudioPlayback",
            "AutoConnectOnStartup",
            "AutoReconnect",
            "BandwidthUnit",
            "BitmapCache",
            "Columns",
            "FixedFrameRate",
            "GraphicsCodec",
            "GraphicsPipeline",
            "HardwareAcceleration",
            "HardwareDecodeLimit",
            "LowBandwidthMode",
            "LowLatencyDisplay",
            "PictureQuality",
            "RefreshRate",
            "RenderBackend",
            "SidebarHidden",
            "SidebarWidth",
            "WindowHeight",
            "WindowMaximized",
            "WindowWidth",
        ];
        assert_eq!(keys(&value["Settings"]), expected_settings_keys);
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let data: AppData = serde_json::from_str(r#"{"Profiles":[],"Settings":{}}"#).unwrap();
        assert_eq!(data.settings.columns, 4);
        assert_eq!(data.settings.sidebar_width, 292);
        assert!(data.settings.accept_certificate_warnings);
        assert!(data.settings.low_bandwidth_mode);
        assert!(!data.settings.auto_reconnect);
        assert!(data.settings.bitmap_cache);
        assert_eq!(data.settings.bandwidth_unit, "Mbps");
        // 旧版本写出的配置没有这四项：画质与刷新率走「自动」，不固定帧率，硬件加速开着。
        assert_eq!(data.settings.picture_quality, PictureQuality::Auto);
        assert_eq!(data.settings.refresh_rate, RefreshRate::Auto);
        assert!(!data.settings.fixed_frame_rate);
        assert!(data.settings.hardware_acceleration);
        assert!(
            data.settings.audio_playback,
            "旧配置没有这一项时默认播放远程声音"
        );
    }

    #[test]
    fn picture_quality_round_trips_and_rejects_nothing() {
        for quality in PictureQuality::ALL {
            let text = serde_json::to_string(&quality).unwrap();
            let back: PictureQuality = serde_json::from_str(&text).unwrap();
            assert_eq!(back, quality, "{text} 应能原样读回");
        }
        assert_eq!(
            serde_json::to_string(&PictureQuality::Smooth).unwrap(),
            "\"Smooth\""
        );
        // 认不出的取值不报错：回退到「自动」，而不是让整份配置读不出来。
        // （值不是字符串——比如手改成数字——仍按格式错误处理，与其它字段一致。）
        for text in ["\"UltraHD\"", "\"\"", "\"流畅\"", "null"] {
            let back: PictureQuality = serde_json::from_str(text).unwrap();
            assert_eq!(back, PictureQuality::Auto, "{text} 应回退为自动");
        }
    }

    #[test]
    fn refresh_rate_round_trips_and_reports_its_hertz() {
        for rate in RefreshRate::ALL {
            let text = serde_json::to_string(&rate).unwrap();
            let back: RefreshRate = serde_json::from_str(&text).unwrap();
            assert_eq!(back, rate, "{text} 应能原样读回");
            assert_eq!(rate.hertz().is_some(), rate != RefreshRate::Auto);
        }
        assert_eq!(RefreshRate::Hz144.hertz(), Some(144));
        assert_eq!(RefreshRate::Hz360.hertz(), Some(360));
        assert_eq!(RefreshRate::Auto.hertz(), None);
        for text in ["\"Hz90\"", "\"144\"", "null"] {
            let back: RefreshRate = serde_json::from_str(text).unwrap();
            assert_eq!(back, RefreshRate::Auto, "{text} 应回退为自动");
        }
    }

    #[test]
    fn every_choice_has_its_own_display_name() {
        let qualities: Vec<&str> = PictureQuality::ALL
            .iter()
            .map(|quality| quality.label())
            .collect();
        assert_eq!(qualities, vec!["流畅", "高清", "超清", "原画", "自动"]);
        let rates: Vec<&str> = RefreshRate::ALL.iter().map(|rate| rate.label()).collect();
        assert_eq!(
            rates,
            vec!["30Hz", "60Hz", "144Hz", "240Hz", "360Hz", "自动"]
        );
    }

    #[test]
    fn new_id_is_32_lowercase_hex() {
        let id = RdpProfile::new_id();
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
    }

    #[test]
    fn default_profile_uses_documented_defaults() {
        let p = RdpProfile::default();
        assert_eq!(p.name, "");
        assert_eq!(p.host, "");
        assert_eq!(p.port, 3389);
        assert_eq!(p.username, "");
        assert_eq!(p.encrypted_password, "");
        assert_eq!(p.display_mode, DisplayMode::Dynamic);
        assert_eq!(p.desktop_width, 1920);
        assert_eq!(p.desktop_height, 1080);
        assert_eq!(p.color_depth, 32);
        assert!(!p.show_connection_bar);
        assert!(!p.start_focused);
        assert_eq!(p.password, "");
        assert!(!p.password_unavailable);
        assert_eq!(p.id.len(), 32);
    }

    #[test]
    fn display_name_falls_back_to_host() {
        let mut p = profile();
        assert_eq!(p.display_name(), "192.168.1.10");
        p.name = "  ".into();
        assert_eq!(p.display_name(), "192.168.1.10");
        p.name = "生产环境".into();
        assert_eq!(p.display_name(), "生产环境");
    }

    #[test]
    fn profile_object_deserializes_from_json() {
        let json = r#"{
            "Id": "0123456789abcdef0123456789abcdef",
            "Name": "生产环境",
            "Host": "10.0.0.5",
            "Port": 3390,
            "Username": "administrator",
            "EncryptedPassword": "AQAAANCMnd8BFdERjHoAwE/Cl+sBAAAA",
            "DisplayMode": "Scroll",
            "DesktopWidth": 2560,
            "DesktopHeight": 1440,
            "ColorDepth": 24,
            "ShowConnectionBar": true,
            "StartFocused": true
        }"#;
        let p: RdpProfile = serde_json::from_str(json).unwrap();
        assert_eq!(p.id, "0123456789abcdef0123456789abcdef");
        assert_eq!(p.name, "生产环境");
        assert_eq!(p.host, "10.0.0.5");
        assert_eq!(p.port, 3390);
        assert_eq!(p.username, "administrator");
        assert_eq!(p.encrypted_password, "AQAAANCMnd8BFdERjHoAwE/Cl+sBAAAA");
        assert_eq!(p.display_mode, DisplayMode::Scroll);
        assert_eq!(p.desktop_width, 2560);
        assert_eq!(p.desktop_height, 1440);
        assert_eq!(p.color_depth, 24);
        assert!(p.show_connection_bar);
        assert!(p.start_focused);
        // #[serde(skip)] 字段不参与反序列化
        assert_eq!(p.password, "");
        assert!(!p.password_unavailable);
    }

    #[test]
    fn explicit_nulls_deserialize_and_normalize() {
        let json = r#"{"Profiles":[null,{"Id":null,"Name":null,"Host":"1.2.3.4","Port":null,"Username":null,"EncryptedPassword":null,"DisplayMode":null,"DesktopWidth":null,"DesktopHeight":null,"ColorDepth":null,"ShowConnectionBar":null,"StartFocused":null}],"Settings":{"Columns":null,"AspectRatio":null,"WindowWidth":null,"WindowHeight":null,"WindowMaximized":null,"AutoConnectOnStartup":null,"AcceptCertificateWarnings":null,"SidebarWidth":null,"SidebarHidden":null,"LowBandwidthMode":null,"AutoReconnect":null,"BitmapCache":null,"PictureQuality":null,"RefreshRate":null,"FixedFrameRate":null,"HardwareAcceleration":null,"AudioPlayback":null}}"#;
        let mut data: AppData = serde_json::from_str(json).unwrap();

        // null 元素被丢弃，只保留一个 profile
        assert_eq!(data.profiles.len(), 1);
        let p = &mut data.profiles[0];
        p.normalize();
        assert_eq!(p.host, "1.2.3.4");
        assert_eq!(p.port, 3389);
        assert_eq!(p.desktop_width, 1920);
        assert_eq!(p.desktop_height, 1080);
        assert_eq!(p.color_depth, 32);
        assert_eq!(p.display_mode, DisplayMode::Dynamic);
        assert_eq!(p.name, "");
        assert_eq!(p.username, "");
        assert_eq!(p.encrypted_password, "");
        assert!(!p.show_connection_bar);
        assert!(!p.start_focused);
        assert_eq!(p.id.len(), 32);

        data.settings.normalize();
        assert_eq!(data.settings, AppSettings::default());
    }

    #[test]
    fn saved_choices_survive_a_round_trip() {
        let data = AppData {
            settings: AppSettings {
                picture_quality: PictureQuality::High,
                refresh_rate: RefreshRate::Hz240,
                fixed_frame_rate: true,
                hardware_acceleration: false,
                audio_playback: false,
                ..AppSettings::default()
            },
            ..AppData::default()
        };
        let text = serde_json::to_string(&data).unwrap();
        assert!(text.contains("\"PictureQuality\":\"High\""));
        assert!(text.contains("\"RefreshRate\":\"Hz240\""));
        assert!(text.contains("\"FixedFrameRate\":true"));
        assert!(text.contains("\"HardwareAcceleration\":false"));
        assert!(text.contains("\"AudioPlayback\":false"));

        let mut back: AppData = serde_json::from_str(&text).unwrap();
        back.settings.normalize();
        assert_eq!(back, data);
    }

    #[test]
    fn null_profiles_and_settings_fall_back_to_defaults() {
        let data: AppData = serde_json::from_str(r#"{"Profiles":null,"Settings":null}"#).unwrap();
        assert!(data.profiles.is_empty());
        assert_eq!(data.settings, AppSettings::default());
    }

    /// 图形管线默认开着；配置文件里没有这一项、或者写着 null，都按开着处理。
    #[test]
    fn a_missing_or_null_graphics_pipeline_setting_turns_it_on() {
        let missing: AppSettings = serde_json::from_str("{}").expect("空对象");
        assert!(missing.graphics_pipeline);

        let null: AppSettings =
            serde_json::from_str(r#"{"GraphicsPipeline":null}"#).expect("显式 null");
        assert!(null.graphics_pipeline);

        let off: AppSettings =
            serde_json::from_str(r#"{"GraphicsPipeline":false}"#).expect("显式关闭");
        assert!(!off.graphics_pipeline);
    }

    /// 图形管线编码默认 AVC444（Windows 远端只在这一档才启用显卡编码）；
    /// 缺项、null 与认不出的写法都回到默认。
    #[test]
    fn the_graphics_codec_defaults_to_avc444() {
        let missing: AppSettings = serde_json::from_str("{}").expect("空对象");
        assert_eq!(missing.graphics_codec, GraphicsCodec::Avc444);

        let null: AppSettings =
            serde_json::from_str(r#"{"GraphicsCodec":null}"#).expect("显式 null");
        assert_eq!(null.graphics_codec, GraphicsCodec::Avc444);

        let unknown: AppSettings =
            serde_json::from_str(r#"{"GraphicsCodec":"Hevc"}"#).expect("认不出的写法");
        assert_eq!(unknown.graphics_codec, GraphicsCodec::Avc444);

        let avc420: AppSettings =
            serde_json::from_str(r#"{"GraphicsCodec":"Avc420"}"#).expect("显式 AVC420");
        assert_eq!(avc420.graphics_codec, GraphicsCodec::Avc420);
    }

    /// 硬解上限超出范围时夹回 1..=32；缺项与 null 都回到默认的 10 路。
    #[test]
    fn the_hardware_decode_limit_is_clamped_and_defaults_to_ten() {
        let missing: AppSettings = serde_json::from_str("{}").expect("空对象");
        assert_eq!(missing.hardware_decode_limit, 10);

        let null: AppSettings =
            serde_json::from_str(r#"{"HardwareDecodeLimit":null}"#).expect("显式 null");
        assert_eq!(null.hardware_decode_limit, 10);

        let mut too_small = AppSettings {
            hardware_decode_limit: 0,
            ..AppSettings::default()
        };
        too_small.normalize();
        assert_eq!(too_small.hardware_decode_limit, 1);

        let mut too_big = AppSettings {
            hardware_decode_limit: 999,
            ..AppSettings::default()
        };
        too_big.normalize();
        assert_eq!(too_big.hardware_decode_limit, 32);
    }

    #[test]
    fn unknown_display_mode_falls_back_to_fit() {
        let p: RdpProfile =
            serde_json::from_str(r#"{"Host":"h","DisplayMode":"Whatever"}"#).unwrap();
        assert_eq!(p.display_mode, DisplayMode::Fit);
    }
}
