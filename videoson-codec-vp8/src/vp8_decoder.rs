extern crate alloc;

use alloc::collections::VecDeque;

use oxideav_vp8::state::Vp8DecoderState;

use videoson_core::{
    CodecType, Packet, Result, VideoCodecParams, VideoDecoder, VideoDecoderOptions, VideoFrame,
    VideoOutputFormat, VideoStreamInfo, VideosonError, interleave_uv_nv12,
};

/// VP8 reports no colour, and its bitstream cannot be made to.
///
/// RFC 6386 §9.2 puts two bits in the key frame header, and neither one says
/// anything about the colour a stream actually is:
///
/// * `color_space` is defined with a single legal value — `0`, "YUV color
///   space similar to" BT.601 — and `1` is reserved forever. "Similar to" is
///   doing the work here: encoders write `0` for HD VP8 too, so taking it
///   literally would report BT.601 for content that is BT.709 and render it
///   with the wrong matrix.
/// * `clamping_type` says whether reconstruction may leave the nominal 0..255
///   range, so the decoder should clamp. It is a statement about 8-bit
///   overflow, not about 16..235 studio swing versus full range, so it cannot
///   stand in for `video_full_range_flag` either.
///
/// So the header is genuinely empty of colour, and these frames keep
/// `ColorInfo::default()` — `signalled: false` with every code point at
/// `CICP_UNSPECIFIED`. Callers must apply their own documented fallback. For a
/// container that carries colour out-of-band, that is where the real answer
/// is: Matroska's `Colour` element, or ISO-BMFF's `colr` box.
pub struct Vp8Decoder {
    params: VideoCodecParams,
    opts: VideoDecoderOptions,
    dec: Vp8DecoderState,
    queued: VecDeque<VideoFrame>,
    stream_info: Option<VideoStreamInfo>,
}

impl Vp8Decoder {
    fn wants_nv12(&self) -> bool {
        matches!(self.opts.output_format, VideoOutputFormat::Nv12)
    }

    fn push_frame(
        &mut self,
        f: oxideav_vp8::decoder::Vp8DecodedFrame,
        pts: Option<i64>,
    ) -> Result<()> {
        let w = f.width as usize;
        let h = f.height as usize;
        let cw = (w + 1) / 2;
        let ch = (h + 1) / 2;

        // Reject non-4:2:0 chroma
        if (!f.u.is_empty() && (f.u.len() / cw.max(1)) > ch)
            || (!f.v.is_empty() && (f.v.len() / cw.max(1)) > ch)
        {
            return Err(VideosonError::Unsupported(
                "VP8: only 4:2:0 chroma is supported",
            ));
        }

        let frame = if self.wants_nv12() {
            let uv = interleave_uv_nv12(&f.u, cw, &f.v, cw, cw, ch)?;
            VideoFrame::new_nv12_u8(f.width, f.height, w, cw * 2, f.y, uv).with_pts(pts)
        } else {
            VideoFrame::new_yuv420_u8(f.width, f.height, w, cw, cw, f.y, f.u, f.v).with_pts(pts)
        };
        self.stream_info = Some(VideoStreamInfo {
            codec: CodecType::VP8,
            width: frame.width,
            height: frame.height,
            pixfmt: frame.pixfmt,
            bit_depth: frame.bit_depth,
            color_info: frame.color_info,
            max_reorder_frames: Some(0),
        });
        self.queued.push_back(frame);
        Ok(())
    }
}

impl VideoDecoder for Vp8Decoder {
    fn try_new(params: &VideoCodecParams, opts: &VideoDecoderOptions) -> Result<Self> {
        if params.codec != CodecType::VP8 {
            return Err(VideosonError::InvalidData("params.codec is not VP8"));
        }

        if matches!(opts.output_format, VideoOutputFormat::P010) {
            return Err(VideosonError::Unsupported(
                "P010 output is not supported for VP8",
            ));
        }

        let dec = match opts.max_pixels {
            Some(cap) => Vp8DecoderState::new().with_max_pixels_per_frame(cap),
            None => Vp8DecoderState::new(),
        };

        Ok(Self {
            params: params.clone(),
            opts: *opts,
            dec,
            queued: VecDeque::new(),
            stream_info: None,
        })
    }

    fn codec_params(&self) -> &VideoCodecParams {
        &self.params
    }

    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        let frame = self
            .dec
            .decode_frame(&packet.data)
            .map_err(|e| VideosonError::Message(alloc::format!("VP8: {e}").into()))?;

        // Invisible alt-ref frames update decoder state but are not displayed.
        if self.dec.last_frame_shown() == Some(false) {
            return Ok(());
        }

        self.push_frame(frame, packet.pts)
    }

    fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
        Ok(self.queued.pop_front())
    }

    fn send_eos(&mut self) -> Result<()> {
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.dec = match self.opts.max_pixels {
            Some(cap) => Vp8DecoderState::new().with_max_pixels_per_frame(cap),
            None => Vp8DecoderState::new(),
        };
        self.queued.clear();
        self.stream_info = None;
        Ok(())
    }

    fn requested_output_format(&self) -> VideoOutputFormat {
        match self.opts.output_format {
            VideoOutputFormat::Nv12 => VideoOutputFormat::Nv12,
            VideoOutputFormat::Native | VideoOutputFormat::Yuv420 => VideoOutputFormat::Yuv420,
            VideoOutputFormat::P010 => VideoOutputFormat::Yuv420,
        }
    }

    fn output_params(&self) -> Option<VideoStreamInfo> {
        self.stream_info
    }
}
