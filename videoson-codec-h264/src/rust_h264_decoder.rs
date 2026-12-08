extern crate alloc;

use alloc::collections::VecDeque;
use alloc::string::ToString;
use alloc::vec::Vec;

use oxideav_h264::sps::Sps;
use rust_h264::decoder::Decoder as Inner;
use rust_h264::nal::{NalUnit, NalUnitType, parse_annex_b, parse_avcc, parse_avcc_config};

use videoson_core::{
    CICP_UNSPECIFIED, CodecType, ColorInfo, NalFormat, Packet, PixelFormat, PlaneData, Result,
    VideoCodecParams, VideoDecoder, VideoDecoderOptions, VideoFrame, VideoFramePlanes,
    VideoOutputFormat, VideoPlane, VideoStreamInfo, VideosonError, interleave_uv_nv12,
    require_plane_len,
};

struct OrderedFrame {
    gop: u32,
    poc: i32,
    frame: VideoFrame,
}

fn is_vcl_nal(nal: &NalUnit<'_>) -> bool {
    matches!(
        nal.nal_unit_type,
        NalUnitType::Slice | NalUnitType::SliceIdr
    )
}

/// Read the CICP triple out of an H.264 SPS RBSP — the bytes *after* the NAL
/// header, with emulation prevention already stripped.
///
/// §E.3.1: an absent `vui_parameters`, an absent `video_signal_type`,
/// or `colour_description_present_flag == 0` all leave the fields
/// unspecified. `None` reports that, so callers can apply their own
/// fallback rather than decoding zeros as a real signal.
pub fn cicp_from_sps_rbsp(rbsp: &[u8]) -> Option<ColorInfo> {
    let signal = Sps::parse(rbsp).ok()?.vui?.video_signal_type?;
    let d = signal.colour_description;
    Some(ColorInfo {
        primaries: d.as_ref().map_or(CICP_UNSPECIFIED, |d| d.colour_primaries),
        transfer: d
            .as_ref()
            .map_or(CICP_UNSPECIFIED, |d| d.transfer_characteristics),
        matrix: d
            .as_ref()
            .map_or(CICP_UNSPECIFIED, |d| d.matrix_coefficients),
        full_range: signal.video_full_range_flag,
        signalled: true,
    })
}

/// As [`cicp_from_sps_rbsp`], for a NAL known to be an SPS.
fn cicp_from_sps_nal(nal: &NalUnit<'_>) -> Option<ColorInfo> {
    if !matches!(nal.nal_unit_type, NalUnitType::Sps) {
        return None;
    }
    cicp_from_sps_rbsp(&nal.rbsp)
}

fn reorder_from_sps_rbsp(rbsp: &[u8]) -> Option<Option<usize>> {
    let sps = Sps::parse(rbsp).ok()?;
    Some(
        sps.vui
            .and_then(|vui| vui.bitstream_restriction)
            .map(|restriction| restriction.max_num_reorder_frames as usize),
    )
}

fn reorder_from_sps_nal(nal: &NalUnit<'_>) -> Option<Option<usize>> {
    if !matches!(nal.nal_unit_type, NalUnitType::Sps) {
        return None;
    }
    reorder_from_sps_rbsp(&nal.rbsp)
}

fn strip_avcc_box(extradata: &[u8]) -> &[u8] {
    if extradata.len() >= 8 && &extradata[4..8] == b"avcC" {
        &extradata[8..]
    } else {
        extradata
    }
}

/// Display-order hold-back signalled by an `AVCDecoderConfigurationRecord`.
///
/// `None` when the record cannot be parsed. A parsed record without a
/// `bitstream_restriction` block reports `Some(0)`, the value callers have
/// always used when the stream does not state a hold-back.
pub fn avcc_reorder_depth(extradata: &[u8]) -> Option<usize> {
    let config = parse_avcc_config(strip_avcc_box(extradata)).ok()?;
    Some(
        config
            .sps_nals
            .first()
            .and_then(reorder_from_sps_nal)
            .flatten()
            .unwrap_or(0),
    )
}

pub struct RustH264Decoder {
    params: VideoCodecParams,
    opts: VideoDecoderOptions,
    nal_format: NalFormat,
    avcc_length_size: Option<usize>,
    color: ColorInfo,
    dec: Inner,
    queued: VecDeque<VideoFrame>,
    pending: Vec<OrderedFrame>,
    idr_count: u32,
    in_idr_picture: bool,
    pending_pts: Option<i64>,
    max_reorder_frames: Option<usize>,
    stream_info: Option<VideoStreamInfo>,
}

impl RustH264Decoder {
    fn map_err<E: core::fmt::Display>(e: E) -> VideosonError {
        VideosonError::Message(e.to_string().into())
    }

    fn wants_nv12(&self) -> bool {
        matches!(self.opts.output_format, VideoOutputFormat::Nv12)
    }

    fn push_frame(&mut self, f: rust_h264::decoder::Frame, pts: Option<i64>) -> Result<()> {
        let poc = f.pic_order_cnt;
        let frame = if f.bit_depth > 8 {
            self.frame_u16(&f, pts)?
        } else {
            self.frame_u8(&f, pts)?
        };
        let frame = frame.with_color_info(self.color);
        self.stream_info = Some(VideoStreamInfo {
            codec: CodecType::H264,
            width: frame.width,
            height: frame.height,
            pixfmt: frame.pixfmt,
            bit_depth: frame.bit_depth,
            color_info: frame.color_info,
            max_reorder_frames: self.max_reorder_frames,
        });
        let gop = self.idr_count;
        self.pending.push(OrderedFrame { gop, poc, frame });
        Ok(())
    }

    fn frame_u16(
        &self,
        f: &rust_h264::decoder::Frame,
        pts: Option<i64>,
    ) -> Result<VideoFrame> {
        let w = f.width as usize;
        let h = f.height as usize;
        if f.y.len() < w * h * 2 {
            return Err(VideosonError::InvalidData(
                "H.264: decoded Y plane smaller than expected dimensions",
            ));
        }
        let to_u16 = |bytes: &[u8], want: usize| -> Vec<u16> {
            let n = core::cmp::min(bytes.len() / 2, want);
            bytes[..n * 2]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect()
        };
        let y = to_u16(&f.y, w * h);
        if f.u.is_empty() && f.v.is_empty() {
            return Ok(VideoFrame {
                width: f.width,
                height: f.height,
                planes: VideoFramePlanes::Mono,
                pixfmt: PixelFormat::Gray,
                bit_depth: f.bit_depth,
                pts,
                plane_data: alloc::vec![VideoPlane {
                    stride: w,
                    data: PlaneData::U16(y),
                }],
                color_info: ColorInfo::default(),
                poc: None,
            });
        }
        let cw = (w + 1) / 2;
        let is_420 = matches!(f.chroma_format, rust_h264::decoder::ChromaFormat::Yuv420);
        let ch = if is_420 { (h + 1) / 2 } else { h };
        let chroma_samples = cw * ch;
        let grey = 1u16 << (f.bit_depth - 1);
        let conv = |bytes: &[u8]| -> Result<Vec<u16>> {
            if self.opts.tolerate_truncated_chroma {
                let mut out = to_u16(bytes, chroma_samples);
                out.resize(chroma_samples, grey);
                Ok(out)
            } else {
                require_plane_len(
                    bytes.len() / 2,
                    cw,
                    cw,
                    ch,
                    "H.264: chroma plane too short",
                )?;
                Ok(to_u16(bytes, chroma_samples))
            }
        };
        let u = conv(&f.u)?;
        let v = conv(&f.v)?;
        let frame = if is_420 {
            VideoFrame::new_yuv420_u16(f.width, f.height, w, cw, cw, y, u, v, f.bit_depth)
        } else {
            VideoFrame::new_yuv422_u16(f.width, f.height, w, cw, cw, y, u, v, f.bit_depth)
        };
        Ok(frame.with_pts(pts))
    }

    fn frame_u8(
        &self,
        f: &rust_h264::decoder::Frame,
        pts: Option<i64>,
    ) -> Result<VideoFrame> {
        let w = f.width as usize;
        let h = f.height as usize;

        if f.y.len() < w * h {
            return Err(VideosonError::InvalidData(
                "H.264: decoded Y plane smaller than expected dimensions",
            ));
        }
        let y_visible = &f.y[..w * h];

        let is_mono = f.u.is_empty() && f.v.is_empty();
        let frame = if is_mono {
            VideoFrame::new_mono_u8(f.width, f.height, w, y_visible.to_vec()).with_pts(pts)
        } else {
            let cw = (w + 1) / 2;
            let is_420 = matches!(f.chroma_format, rust_h264::decoder::ChromaFormat::Yuv420);
            let ch = if is_420 { (h + 1) / 2 } else { h };
            let chroma_samples = cw * ch;
            // Treat this as monochrome even without tolerate_truncated_chroma.
            let floor_samples = (w / 2) * (h / 2);
            if f.u.len() == floor_samples
                && f.v.len() == floor_samples
                && floor_samples != chroma_samples
            {
                VideoFrame::new_mono_u8(f.width, f.height, w, y_visible.to_vec()).with_pts(pts)
            } else {
                // Chroma plane validation (strict by default).
                if self.opts.tolerate_truncated_chroma {
                    let mut u_buf = alloc::vec![0u8; chroma_samples];
                    let u_copy = core::cmp::min(f.u.len(), chroma_samples);
                    u_buf[..u_copy].copy_from_slice(&f.u[..u_copy]);

                    let mut v_buf = alloc::vec![0u8; chroma_samples];
                    let v_copy = core::cmp::min(f.v.len(), chroma_samples);
                    v_buf[..v_copy].copy_from_slice(&f.v[..v_copy]);

                    if is_420 && self.wants_nv12() {
                        let uv = interleave_uv_nv12(&u_buf, cw, &v_buf, cw, cw, ch)?;
                        VideoFrame::new_nv12_u8(
                            f.width,
                            f.height,
                            w,
                            cw * 2,
                            y_visible.to_vec(),
                            uv,
                        )
                        .with_pts(pts)
                    } else if is_420 {
                        VideoFrame::new_yuv420_u8(
                            f.width,
                            f.height,
                            w,
                            cw,
                            cw,
                            y_visible.to_vec(),
                            u_buf,
                            v_buf,
                        )
                        .with_pts(pts)
                    } else {
                        VideoFrame::new_yuv422_u8(
                            f.width,
                            f.height,
                            w,
                            cw,
                            cw,
                            y_visible.to_vec(),
                            u_buf,
                            v_buf,
                        )
                        .with_pts(pts)
                    }
                } else {
                    require_plane_len(f.u.len(), cw, cw, ch, "H.264: U plane too short")?;
                    require_plane_len(f.v.len(), cw, cw, ch, "H.264: V plane too short")?;

                    if is_420 && self.wants_nv12() {
                        let uv = interleave_uv_nv12(&f.u, cw, &f.v, cw, cw, ch)?;
                        VideoFrame::new_nv12_u8(
                            f.width,
                            f.height,
                            w,
                            cw * 2,
                            y_visible.to_vec(),
                            uv,
                        )
                        .with_pts(pts)
                    } else if is_420 {
                        VideoFrame::new_yuv420_u8(
                            f.width,
                            f.height,
                            w,
                            cw,
                            cw,
                            y_visible.to_vec(),
                            f.u.to_vec(),
                            f.v.to_vec(),
                        )
                        .with_pts(pts)
                    } else {
                        VideoFrame::new_yuv422_u8(
                            f.width,
                            f.height,
                            w,
                            cw,
                            cw,
                            y_visible.to_vec(),
                            f.u.to_vec(),
                            f.v.to_vec(),
                        )
                        .with_pts(pts)
                    }
                }
            }
        };
        Ok(frame)
    }

    fn flush_ready_frames(&mut self) {
        self.pending.sort_by(|a, b| a.poc.cmp(&b.poc));
        let max_poc = match self.pending.last() {
            Some(f) => f.poc,
            None => return,
        };
        let mut ready = Vec::new();
        let mut remaining = Vec::new();
        for f in self.pending.drain(..) {
            if f.poc < max_poc {
                ready.push(f);
            } else {
                remaining.push(f);
            }
        }
        self.pending = remaining;
        for ordered in ready {
            self.queued.push_back(ordered.frame);
        }
        // All-IDR streams never accumulate 2+ pictures: each IDR completes
        // the previous picture and immediately becomes the new max-POC
        // hold-back, so nothing would emit until EOS (observed: 145/145 only
        // at EOS on all-IDR input). An IDR access unit needs no future
        // picture for output, so release a lone pending IDR picture here.
        if self.pending.len() == 1 && self.in_idr_picture {
            if let Some(only) = self.pending.pop() {
                self.queued.push_back(only.frame);
            }
        }
    }

    fn flush_pending_for_gop(&mut self, gop: u32) {
        let mut gop_frames = Vec::new();
        let mut remaining = Vec::new();
        for f in self.pending.drain(..) {
            if f.gop == gop {
                gop_frames.push(f);
            } else {
                remaining.push(f);
            }
        }
        self.pending = remaining;
        gop_frames.sort_by(|a, b| a.poc.cmp(&b.poc));
        for ordered in gop_frames {
            self.queued.push_back(ordered.frame);
        }
    }

    fn drain_all_pending(&mut self) {
        self.pending.sort_by(|a, b| match a.gop.cmp(&b.gop) {
            core::cmp::Ordering::Equal => a.poc.cmp(&b.poc),
            other => other,
        });
        for ordered in self.pending.drain(..) {
            self.queued.push_back(ordered.frame);
        }
    }

    fn feed_nal(&mut self, nal: &NalUnit<'_>, pts: Option<i64>) -> Result<()> {
        let is_idr = matches!(nal.nal_unit_type, NalUnitType::SliceIdr);

        if let Some(color) = cicp_from_sps_nal(nal) {
            self.color = color;
        }
        if let Some(depth) = reorder_from_sps_nal(nal) {
            self.max_reorder_frames = depth;
        }

        match self.dec.decode_nal(nal) {
            Ok(Some(frame)) => {
                // decode_nal returns the PREVIOUS completed picture.
                // Its PTS was stored when its first VCL slice was fed.
                self.push_frame(frame, self.pending_pts)?;
            }
            Ok(None) => {}
            Err(e) => return Err(Self::map_err(e)),
        }

        // Continuous flush: emit all pending frames except the one with the
        // highest POC — ensures frames flow with minimal latency while
        // preserving POC order.
        self.flush_ready_frames();

        // IDR handling fires once per IDR access unit, not once per slice NAL.
        // A multi-slice IDR stream may have several SliceIdr NALs; only the
        // first one should flush the GOP and increment the counter.
        if is_idr && !self.in_idr_picture {
            if self.pending.iter().any(|f| f.gop == self.idr_count) {
                self.flush_pending_for_gop(self.idr_count);
            }
            self.idr_count += 1;
            self.in_idr_picture = true;
        } else if is_vcl_nal(nal) && !is_idr {
            // First VCL NAL of a non-IDR picture ends the IDR access unit.
            self.in_idr_picture = false;
        }

        // Track PTS for the picture currently being decoded.
        if is_vcl_nal(nal) {
            self.pending_pts = pts;
        }

        Ok(())
    }

    fn prime_with_avcc_extradata(&mut self) -> Result<()> {
        if self.params.extradata.is_empty() {
            return Ok(());
        }

        let payload = strip_avcc_box(&self.params.extradata);
        let cfg = parse_avcc_config(payload).map_err(Self::map_err)?;
        self.avcc_length_size = Some(cfg.length_size);

        if let Some(color) = cfg.sps_nals.first().and_then(cicp_from_sps_nal) {
            self.color = color;
        }
        if let Some(depth) = cfg.sps_nals.first().and_then(reorder_from_sps_nal) {
            self.max_reorder_frames = depth;
        }

        for nal in cfg.sps_nals.iter().chain(cfg.pps_nals.iter()) {
            let _ = self.dec.decode_nal(nal).map_err(Self::map_err)?;
        }
        Ok(())
    }

    fn parse_packet_nals<'a>(&self, data: &'a [u8]) -> Vec<NalUnit<'a>> {
        match self.nal_format {
            NalFormat::AnnexB => parse_annex_b(data),
            NalFormat::Avcc { nal_len_size } => {
                let n = self.avcc_length_size.unwrap_or(nal_len_size as usize);
                parse_avcc(data, n)
            }
            _ => parse_annex_b(data),
        }
    }
}

impl VideoDecoder for RustH264Decoder {
    fn try_new(params: &VideoCodecParams, opts: &VideoDecoderOptions) -> Result<Self> {
        if params.codec != CodecType::H264 {
            return Err(VideosonError::InvalidData("params.codec is not H264"));
        }

        if matches!(opts.output_format, VideoOutputFormat::P010) {
            return Err(VideosonError::Unsupported(
                "P010 output is not supported for H.264",
            ));
        }

        let nal_format = params.nal_format.unwrap_or(NalFormat::AnnexB);

        let mut me = Self {
            params: params.clone(),
            opts: *opts,
            nal_format,
            avcc_length_size: None,
            color: ColorInfo::default(),
            dec: Inner::new(),
            queued: VecDeque::new(),
            pending: Vec::new(),
            idr_count: 0,
            in_idr_picture: false,
            pending_pts: None,
            max_reorder_frames: None,
            stream_info: None,
        };

        if matches!(me.nal_format, NalFormat::Avcc { .. }) {
            me.prime_with_avcc_extradata()?;
        }

        Ok(me)
    }

    fn codec_params(&self) -> &VideoCodecParams {
        &self.params
    }

    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        let nals = self.parse_packet_nals(&packet.data);
        for nal in &nals {
            self.feed_nal(nal, packet.pts)?;
        }
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
        Ok(self.queued.pop_front())
    }

    fn send_eos(&mut self) -> Result<()> {
        if let Some(frame) = self.dec.flush() {
            self.push_frame(frame, self.pending_pts)?;
        }
        self.drain_all_pending();
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.dec = Inner::new();
        self.queued.clear();
        self.pending.clear();
        self.idr_count = 0;
        self.in_idr_picture = false;
        self.pending_pts = None;
        self.avcc_length_size = None;
        self.color = ColorInfo::default();
        self.max_reorder_frames = None;
        self.stream_info = None;

        if matches!(self.nal_format, NalFormat::Avcc { .. }) {
            self.prime_with_avcc_extradata()?;
        }
        Ok(())
    }

    fn requested_output_format(&self) -> VideoOutputFormat {
        // NOTE: if the stream is monochrome the returned frame will be
        // PixelFormat::Gray, not Yuv420. requested_output_format() returns
        // the *requested* format; check the frame's pixfmt for actual format.
        VideoOutputFormat::Yuv420
    }

    fn output_params(&self) -> Option<VideoStreamInfo> {
        self.stream_info
    }
}

#[cfg(test)]
mod tests {
    use super::avcc_reorder_depth;
    use alloc::vec::Vec;

    struct BitWriter {
        bytes: Vec<u8>,
        bits: usize,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                bits: 0,
            }
        }

        fn bit(&mut self, value: u32) {
            if self.bits % 8 == 0 {
                self.bytes.push(0);
            }
            if value & 1 != 0 {
                let index = self.bytes.len() - 1;
                self.bytes[index] |= 1 << (7 - self.bits % 8);
            }
            self.bits += 1;
        }

        fn bits(&mut self, value: u32, count: u32) {
            for shift in (0..count).rev() {
                self.bit((value >> shift) & 1);
            }
        }

        fn ue(&mut self, value: u32) {
            let code = value + 1;
            let count = 32 - code.leading_zeros();
            for _ in 1..count {
                self.bit(0);
            }
            self.bits(code, count);
        }
    }

    fn sps(max_reorder_frames: u32) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.bits(66, 8);
        w.bits(0, 8);
        w.bits(40, 8);
        w.ue(0); // seq_parameter_set_id
        w.ue(0); // log2_max_frame_num_minus4
        w.ue(0); // pic_order_cnt_type
        w.ue(0); // log2_max_pic_order_cnt_lsb_minus4
        w.ue(1); // max_num_ref_frames
        w.bit(0); // gaps_in_frame_num_value_allowed_flag
        w.ue(79); // pic_width_in_mbs_minus1
        w.ue(44); // pic_height_in_map_units_minus1
        w.bit(1); // frame_mbs_only_flag
        w.bit(1); // direct_8x8_inference_flag
        w.bit(0); // frame_cropping_flag
        w.bit(1); // vui_parameters_present_flag
        w.bit(0); // aspect_ratio_info_present_flag
        w.bit(0); // overscan_info_present_flag
        w.bit(0); // video_signal_type_present_flag
        w.bit(0); // chroma_loc_info_present_flag
        w.bit(0); // timing_info_present_flag
        w.bit(0); // nal_hrd_parameters_present_flag
        w.bit(0); // vcl_hrd_parameters_present_flag
        w.bit(0); // pic_struct_present_flag
        w.bit(1); // bitstream_restriction_flag
        w.bit(1); // motion_vectors_over_pic_boundaries_flag
        w.ue(0); // max_bytes_per_pic_denom
        w.ue(0); // max_bits_per_mb_denom
        w.ue(0); // log2_max_mv_length_horizontal
        w.ue(0); // log2_max_mv_length_vertical
        w.ue(max_reorder_frames);
        w.ue(4); // max_dec_frame_buffering
        w.bytes
    }

    fn avcc(sps: &[u8], boxed: bool) -> Vec<u8> {
        let mut nal = alloc::vec![0x67];
        nal.extend_from_slice(sps);
        let mut record = alloc::vec![1, 66, 0, 40, 0xFF, 0xE1];
        record.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        record.extend_from_slice(&nal);
        record.push(0);
        if boxed {
            let mut out = (record.len() as u32 + 8).to_be_bytes().to_vec();
            out.extend_from_slice(b"avcC");
            out.extend_from_slice(&record);
            out
        } else {
            record
        }
    }

    #[test]
    fn reads_max_num_reorder_frames() {
        let record = avcc(&sps(2), false);
        assert_eq!(avcc_reorder_depth(&record), Some(2));
        assert_eq!(avcc_reorder_depth(&avcc(&sps(0), true)), Some(0));
    }
}
