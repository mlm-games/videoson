extern crate alloc;

use alloc::vec::Vec;

use crate::{ColorInfo, Packet, Result, VideoFrame};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodecType {
    H264,
    AV1,
    VP9,
    VP8,
    H265,
    Theora,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PixelFormat {
    Gray,
    Yuv420,
    Yuv422,
    Yuv444,
    Nv12,
    P010,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum VideoFramePlanes {
    Mono,
    Yuv420,
    Yuv422,
    Yuv444,
    Nv12,
    P010,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NalFormat {
    AnnexB,
    Avcc { nal_len_size: u8 },
    Hvcc { nal_len_size: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoOutputFormat {
    #[default]
    Native,
    Yuv420,
    Nv12,
    P010,
}

#[derive(Debug, Clone)]
pub struct VideoCodecParams {
    pub codec: CodecType,
    pub coded_width: u32,
    pub coded_height: u32,
    pub extradata: Vec<u8>,
    pub nal_format: Option<NalFormat>,
}

impl VideoCodecParams {
    pub fn new(codec: CodecType) -> Self {
        Self {
            codec,
            coded_width: 0,
            coded_height: 0,
            extradata: Vec::new(),
            nal_format: None,
        }
    }
}

/// Description of the frames a decoder emits.
///
/// Stream-level properties belong to the stream, not to every frame. A
/// decoder returns this once it has parsed enough of the bitstream to state
/// them, and updates it when the stream changes shape. Width and height are
/// the output (cropped) dimensions, `pixfmt` and `bit_depth` describe the
/// decoder's current output, and `max_reorder_frames` is the display-order
/// hold-back when the bitstream states one. Per-frame fields remain
/// authoritative for exceptions such as a monochrome picture inside a 4:2:0
/// stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoStreamInfo {
    pub codec: CodecType,
    pub width: u32,
    pub height: u32,
    pub pixfmt: PixelFormat,
    pub bit_depth: u8,
    pub color_info: ColorInfo,
    pub max_reorder_frames: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
pub struct VideoDecoderOptions {
    pub verify: bool,
    pub output_format: VideoOutputFormat,
    /// When set, truncated chroma planes are zero-padded to the expected size
    /// instead of raising `InvalidData`.  This is a compatibility escape hatch
    /// for streams that don't properly signal monochrome (e.g. lessAVC).
    /// Default: `false` (strict validation).
    pub tolerate_truncated_chroma: bool,
    /// Advisory thread budget for decoders with internal parallelism
    /// (e.g. VP9 tile-parallel decode). `None` = serial (1 thread).
    /// `Some(n)` = at most `n` workers (`n==0` is clamped to 1).
    /// Ignored by decoders without parallelism.
    pub threads: Option<usize>,
    /// Maximum allowed frame size in pixels (`width * height`). `None` uses
    /// the decoder's built-in default (VP8: `32_768²`, never rejects a
    /// legal 14-bit frame). Used as a DoS cap – a key frame declaring a
    /// larger size is rejected with `ResourceExhausted` before any
    /// allocation.
    pub max_pixels: Option<u64>,
}

impl Default for VideoDecoderOptions {
    fn default() -> Self {
        Self {
            verify: false,
            output_format: VideoOutputFormat::Native,
            tolerate_truncated_chroma: false,
            threads: None,
            max_pixels: None,
        }
    }
}

// NOTE - Removed `: Send` to support wasm
pub trait VideoDecoder {
    fn try_new(params: &VideoCodecParams, opts: &VideoDecoderOptions) -> Result<Self>
    where
        Self: Sized;

    fn codec_params(&self) -> &VideoCodecParams;

    fn send_packet(&mut self, packet: &Packet) -> Result<()>;

    fn receive_frame(&mut self) -> Result<Option<VideoFrame>>;

    fn send_eos(&mut self) -> Result<()> {
        Ok(())
    }

    /// Reset decoder state as if newly constructed.
    ///
    /// May fail if re-priming codec extradata fails (e.g. corrupted avcC/hvcC).
    fn reset(&mut self) -> Result<()> {
        Ok(())
    }

    /// Set frame duration in microseconds for POC-based PTS re-computation.
    /// Default is no-op; decoders that support POC (e.g. H.265) override
    /// this to correct PTS when the container PTS is mis-muxed.
    fn set_frame_duration_micros(&mut self, _us: u64) {}

    /// Returns the output format the caller requested via `VideoDecoderOptions`.
    ///
    /// This reflects the *requested* format, which the decoder will honour
    /// when possible.  The actual per-frame format may differ:
    ///
    /// | Stream property       | Actual format                     |
    /// |-----------------------|-----------------------------------|
    /// | 8-bit 4:2:0           | matches request (`Yuv420`/`Nv12`) |
    /// | 4:2:2 / 4:4:4         | `Yuv422` / `Yuv444` planar        |
    /// | 10/12-bit colour      | planar (U16 planes), `bit_depth`  |
    /// | Monochrome            | `Gray` (single Y plane)           |
    ///
    /// Always inspect the `VideoFrame` fields (`pixfmt`, `bit_depth`,
    /// `plane_data`) to determine the per-frame pixel format.
    fn requested_output_format(&self) -> VideoOutputFormat {
        VideoOutputFormat::Native
    }

    /// Description of the frames this decoder emits, when known.
    ///
    /// Returns `None` before the decoder has seen enough of the stream to
    /// describe its output. The value can change mid-stream, for example when
    /// a resolution switch or a new sequence parameter set arrives.
    fn output_params(&self) -> Option<VideoStreamInfo> {
        None
    }
}
