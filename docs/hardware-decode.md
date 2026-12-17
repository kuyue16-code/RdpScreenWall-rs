# 硬解（显卡解码）现状与方案

客户端把远端画面解码这件事，全部在 `crates/rdp/src/gfx/` 里。下面按「现在能用什么 /
为什么这么设计 / 还差什么」写。

## 一、H.264 / AVC（已打通）

RDP 的图形管线（MS-RDPEGFX）里有两种 H.264 形式：

| 形式 | 说明 | 客户端要求 |
| --- | --- | --- |
| AVC420 | 一路 H.264，4:2:0 | 解码器能出画面即可 |
| AVC444 | 两路 H.264（主视图 + 色度视图），合成 4:4:4 | 解码器必须交 **YUV 4:2:0 平面**（`submit_returns_yuv420`） |

**关键事实：Windows 的 RDP 服务端只在客户端宣告 AVC444 时才启用 H.264 硬件编码。**
只宣告 AVC420 时，服务端会把能力集确认成不带 AVC 的 V8.1，画面走 ClearCodec 光栅，
客户端一块 H.264 都收不到——悬停提示里的「硬解」就会一直显示「本秒无帧」。

所以本工程的解码器交 **YUV 平面**（`OutputMode::Yuv`），连接时宣告
`avc420=true avc444=true`。实测（win10-1，RTX 3090 Ti）：

```
Advertising EGFX capabilities avc420=true avc444=true
EGFX capabilities confirmed version=656896 avc420=true avc444=true   ← V10.6
```

### 管线各环节

1. **枚举**：`MFTEnumEx` 按「硬件优先 + 全部候选」两轮枚举 H.264→NV12 解码器 MFT，
   按 CLSID 去重；上次通过自检的那个记在 `WINNER`，下一路直接试它。
2. **挂显卡**：`MFT_MESSAGE_SET_D3D_MANAGER` 把进程内共用的 D3D11 设备交给解码器走 DXVA；
   同时在属性上设 `MF_LOW_LATENCY`——硬件解码器默认攒几帧才输出，而 EGFX 逐帧等结果
   （100ms 就 flush、2 秒就丢帧）。
3. **自检**：喂仓库里的 320×240 关键帧夹具，确认输出样本确实落在我们的 D3D11 设备纹理上
   （`is_our_device_buffer`），且画面不是全黑。不通过就不宣告 AVC。
4. **取结果**：锁住显存表面后**直接**换算成 Y/U/V 平面（`with_locked_nv12` +
   `nv12_to_planes`），不再先整块拷出 NV12 再转换——每帧少一遍 3MB 的内存往返。
5. **交回**：解码线程把结果发回通道后 `Notify` 叫醒会话循环立刻取结果；
   8ms 的定时轮询只作为超时兜底。

## 二、HEVC / H.265（解码器已就绪，协议侧还差上游）

- **解码器**：`MfBackend::new_for(Codec::Hevc, OutputMode::Yuv)` 走同一条
  「枚举 → 挂 D3D11 设备管理器 → 设类型」的路；`MFVideoFormat_HEVC` 作为输入子类型。
  仓库里没有 HEVC 夹具，所以自检只确认「建得起来、类型设得上去」，不解码帧。
  测试 `a_hevc_decoder_is_found_when_this_machine_has_one` 在本机报告可用性。
- **协议侧的限制**：HEVC 走 RDPGFX 用的是**未公开的 Azure 能力集**
  （`RDPGFX_CAPVERSION_111/112/113`，FreeRDP 在 `WITH_GFX_AZURE` 下才实现），
  而上游 `ironrdp-egfx` 0.5.1（当前最新）只认 H.264，没有任何 HEVC 的通道。
  因此**本工程现在收不到 HEVC 码流**——服务端不会发，客户端也没有解析它的入口。
  要端到端跑通，需要上游补 HEVC，或在本仓库里 vendored 一份带 Azure 能力集的 EGFX 客户端。

## 三、其它方案与取舍

| 方案 | 状态 | 说明 |
| --- | --- | --- |
| 硬件 MFT + D3D11 设备管理器（DXVA） | 已用 | 主路径 |
| 软件 MFT 兜底 | 未接 | 没有显卡解码器时，本工程**故意不宣告 AVC**（宁可退回 ClearCodec，也不在多路同屏时用 CPU 解 H.264） |
| 输出形式 | YUV 平面 / RGBA | YUV 才能宣告 AVC444（服务端硬件编码的前提）；RGBA 路径留着，随时可接成设置项 |
| 低延迟 | 已用 | `MF_LOW_LATENCY` + 解码结果即唤醒 |

## 四、为什么硬解开着反而可能更费 CPU

AVC444 每个画面是**两个视图**（主 + 色度），各要一次解码与一次读回；管线还要把两个
4:2:0 视图合成 4:4:4 并换算成 RGBA——这部分在 CPU 上。1080p 一帧大约是：
读回 + 拆平面约 2ms × 2 视图，加上游的合成与换算。若同屏多路，这个开销会叠起来。
真机验证过的做法是：先确认服务端确实下发了 H.264（悬停提示里「硬解」出毫秒数），
再按需要调「硬解路数上限」或关掉图形管线对比。
