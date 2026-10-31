//! AV1 decoder wrapping `rav1d-safe`.
//!
//! # PTS caveat
//! `rav1d-safe`'s `decode()` may buffer frames internally and return them
//! out of order or not at all for a given packet. Flushed frames lose their
//! PTS association. This wrapper attaches the submitting packet's PTS to
//! the returned frame, which can attach the wrong timestamp for delayed or
//! reordered output.
//!
//! # License
//! This crate links `rav1d-safe` which is AGPL-3.0-or-commercial. The
//! workspace's default LGPL-2.1 does **not** apply to this crate.

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(not(feature = "std"))]
compile_error!(
    "videoson-codec-rav1d requires the `std` feature; `rav1d-safe` is not no_std compatible"
);

extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;

use rav1d_safe::{ColorRange as Rav1dColorRange, Decoder, Frame, Planes, Settings};
use videoson_core::{
    CodecType, ColorInfo as VideosonColorInfo, Packet, RegisterableVideoDecoder, Result,
    SupportedVideoCodec, VideoCodecParams, VideoDecoder, VideoDecoderOptions, VideoFrame,
    VideoOutputFormat, VideoStreamInfo, VideosonError, interleave_uv_nv12,
};

pub struct Rav1dSafeDecoder {
    params: VideoCodecParams,
    opts: VideoDecoderOptions,
    decoder: Decoder,
    settings: Settings,
    seq_header: Option<Vec<u8>>,
    queued: VecDeque<VideoFrame>,
    pending_pts: VecDeque<Option<i64>>,
    eos_sent: bool,
    stream_info: Option<VideoStreamInfo>,
}

/// Extract the config OBUs from an av1C configuration record.
///
/// MP4 carries the sequence header in `av1C` rather than in the samples, and a
/// decoder rebuilt for a seek is handed only the config record, so the OBUs must
/// be replayed into it or it never learns the stream parameters.
fn seq_header_from_avcc(extradata: &[u8]) -> Option<Vec<u8>> {
    if extradata.len() < 5 || extradata[0] != 0x81 {
        return None;
    }
    let mut pos = 4usize;
    if extradata[3] & 0x01 != 0 {
        pos += 1;
    }
    let obus = extradata.get(pos..)?;
    (!obus.is_empty()).then(|| obus.to_vec())
}

fn settings_from_opts(opts: &VideoDecoderOptions) -> Settings {
    let mut settings = Settings::default();
    settings.threads = opts.threads.unwrap_or(1).clamp(1, 256) as u32;
    settings
}

impl VideoDecoder for Rav1dSafeDecoder {
    fn try_new(params: &VideoCodecParams, opts: &VideoDecoderOptions) -> Result<Self> {
        if params.codec != CodecType::AV1 {
            return Err(VideosonError::InvalidData("not AV1"));
        }

        if matches!(opts.output_format, VideoOutputFormat::P010) {
            return Err(VideosonError::Unsupported(
                "P010 output is not supported for AV1",
            ));
        }

        let settings = settings_from_opts(opts);
        let decoder = Decoder::with_settings(settings.clone())
            .map_err(|e| VideosonError::Message(format!("rav1d init: {e}")))?;
        Ok(Self {
            params: params.clone(),
            opts: *opts,
            seq_header: seq_header_from_avcc(&params.extradata),
            decoder,
            settings,
            queued: VecDeque::new(),
            pending_pts: VecDeque::new(),
            eos_sent: false,
            stream_info: None,
        })
    }

    fn codec_params(&self) -> &VideoCodecParams {
        &self.params
    }

    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        self.pending_pts.push_back(packet.pts);
        match self.decoder.decode(&packet.data) {
            Ok(Some(frame)) => {
                let vf = self.frame_to_video_frame(&frame, packet.pts)?;
                self.note_stream_info(&vf);
                self.queued.push_back(vf);
            }
            Ok(None) => {}
            Err(e) if matches!(e.error(), rav1d_safe::Error::NeedMoreData) => {}
            Err(e) => return Err(VideosonError::Message(format!("rav1d: {e}"))),
        }
        self.drain_pending()
    }

    fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
        if self.queued.is_empty() {
            self.drain_pending()?;
        }
        Ok(self.queued.pop_front())
    }

    fn send_eos(&mut self) -> Result<()> {
        if !self.eos_sent {
            self.eos_sent = true;
            let frames = self
                .decoder
                .flush()
                .map_err(|e| VideosonError::Message(format!("rav1d flush: {e}")))?;
            for frame in frames {
                let pts = self.pending_pts.pop_front().flatten();
                let vf = self.frame_to_video_frame(&frame, pts)?;
                self.note_stream_info(&vf);
                self.queued.push_back(vf);
            }
        }
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.decoder = Decoder::with_settings(self.settings.clone())
            .map_err(|e| VideosonError::Message(alloc::format!("rav1d reset: {e}").into()))?;
        if let Some(header) = self.seq_header.clone() {
            let _ = self.decoder.decode(&header);
        }
        self.queued.clear();
        self.pending_pts.clear();
        self.eos_sent = false;
        self.stream_info = None;
        Ok(())
    }

    fn requested_output_format(&self) -> VideoOutputFormat {
        match self.opts.output_format {
            VideoOutputFormat::Nv12 => VideoOutputFormat::Nv12,
            VideoOutputFormat::Native | VideoOutputFormat::Yuv420 => VideoOutputFormat::Yuv420,
            // AV1 only supports 8-bit YUV420; reject P010 at construction
            VideoOutputFormat::P010 => VideoOutputFormat::Yuv420,
        }
    }

    fn output_params(&self) -> Option<VideoStreamInfo> {
        self.stream_info
    }
}

impl RegisterableVideoDecoder for Rav1dSafeDecoder {
    fn try_registry_new(
        params: &VideoCodecParams,
        opts: &VideoDecoderOptions,
    ) -> Result<Box<dyn VideoDecoder>> {
        Ok(Box::new(Self::try_new(params, opts)?))
    }

    fn supported_codecs() -> &'static [SupportedVideoCodec] {
        &[SupportedVideoCodec {
            codec_type: CodecType::AV1,
            short_name: "av1",
            long_name: "AV1 (rav1d-safe)",
        }]
    }
}

impl Rav1dSafeDecoder {
    fn drain_pending(&mut self) -> Result<()> {
        while let Some(frame) = self
            .decoder
            .get_frame()
            .map_err(|e| VideosonError::Message(format!("rav1d get_frame: {e}")))?
        {
            let pts = self.pending_pts.pop_front().flatten();
            let vf = self.frame_to_video_frame(&frame, pts)?;
            self.note_stream_info(&vf);
            self.queued.push_back(vf);
        }
        Ok(())
    }

    fn note_stream_info(&mut self, frame: &VideoFrame) {
        self.stream_info = Some(VideoStreamInfo {
            codec: CodecType::AV1,
            width: frame.width,
            height: frame.height,
            pixfmt: frame.pixfmt,
            bit_depth: frame.bit_depth,
            color_info: frame.color_info,
            max_reorder_frames: Some(0),
        });
    }

    fn wants_nv12(&self) -> bool {
        matches!(self.opts.output_format, VideoOutputFormat::Nv12)
    }

    fn is_mono(&self, frame: &Frame) -> bool {
        match frame.planes() {
            Planes::Depth8(planes) => planes.u().is_none() && planes.v().is_none(),
            Planes::Depth16(planes) => planes.u().is_none() && planes.v().is_none(),
        }
    }

    fn frame_to_video_frame(&self, frame: &Frame, pts: Option<i64>) -> Result<VideoFrame> {
        let h = frame.height() as usize;
        let w = frame.width() as usize;
        let color_info = rav1d_color_info(frame);

        match frame.planes() {
            Planes::Depth8(planes) => {
                let y_plane = planes.y();
                let cw = (w + 1) / 2;
                let ch = (h + 1) / 2;

                // Pack Y tightly to width.
                let mut y_data = Vec::with_capacity(w * h);
                for row in 0..h {
                    let row_bytes = y_plane.row(row);
                    let take = w.min(row_bytes.len());
                    y_data.extend_from_slice(&row_bytes[..take]);
                }

                if self.is_mono(frame) {
                    return Ok(
                        VideoFrame::new_mono_u8(frame.width(), frame.height(), w, y_data)
                            .with_pts(pts)
                            .with_color_info(color_info),
                    );
                }

                if self.wants_nv12() {
                    let u_plane = planes.u().unwrap();
                    let v_plane = planes.v().unwrap();
                    let u_stride = u_plane.row(0).len();
                    let v_stride = v_plane.row(0).len();
                    let mut u_tmp = Vec::with_capacity(u_stride * ch);
                    let mut v_tmp = Vec::with_capacity(v_stride * ch);
                    for row in 0..ch {
                        u_tmp.extend_from_slice(u_plane.row(row));
                        v_tmp.extend_from_slice(v_plane.row(row));
                    }
                    let uv = interleave_uv_nv12(&u_tmp, u_stride, &v_tmp, v_stride, cw, ch)?;
                    Ok(VideoFrame::new_nv12_u8(
                        frame.width(),
                        frame.height(),
                        w,
                        cw * 2,
                        y_data,
                        uv,
                    )
                    .with_pts(pts)
                    .with_color_info(color_info))
                } else {
                    let u_plane = planes.u().unwrap();
                    let v_plane = planes.v().unwrap();
                    let mut u_data = Vec::with_capacity(cw * ch);
                    let mut v_data = Vec::with_capacity(cw * ch);
                    for row in 0..ch {
                        let u_row = u_plane.row(row);
                        let v_row = v_plane.row(row);
                        let take = cw.min(u_row.len()).min(v_row.len());
                        u_data.extend_from_slice(&u_row[..take]);
                        v_data.extend_from_slice(&v_row[..take]);
                    }
                    Ok(VideoFrame::new_yuv420_u8(
                        frame.width(),
                        frame.height(),
                        w,
                        cw,
                        cw,
                        y_data,
                        u_data,
                        v_data,
                    )
                    .with_pts(pts)
                    .with_color_info(color_info))
                }
            }
            Planes::Depth16(_) => Err(VideosonError::Unsupported("16-bit AV1 not supported")),
        }
    }
}

fn rav1d_color_info(frame: &Frame) -> VideosonColorInfo {
    let ci = frame.color_info();
    VideosonColorInfo {
        primaries: ci.primaries as u8,
        transfer: ci.transfer_characteristics as u8,
        matrix: ci.matrix_coefficients as u8,
        full_range: matches!(ci.color_range, Rav1dColorRange::Full),
        // rav1d reports AV1 `color_config()`, which is always present in a
        // conformant sequence header, so these are genuine codes rather than
        // §E.3.1-unspecified placeholders.
        signalled: true,
    }
}
