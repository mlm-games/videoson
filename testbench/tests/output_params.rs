use anyhow::Result;

use videoson_codec_h265::H265Decoder;
use videoson_codec_vp8::Vp8Decoder;
use videoson_codec_vp9::Vp9Decoder;
use videoson_core::{
    CodecType, Demuxer, NalFormat, Packet, VideoCodecParams, VideoDecoder, VideoDecoderOptions,
};
use videoson_format_ivf::IvfDemuxer;

fn decode_ivf<D: VideoDecoder>(data: Vec<u8>) -> Result<(D, videoson_core::VideoFrame)> {
    let mut demux = IvfDemuxer::new(data)?;
    let params = demux.tracks()[0].codec_params.clone();
    let mut decoder = D::try_new(&params, &VideoDecoderOptions::default())?;
    while let Some(packet) = demux.next_packet()? {
        decoder.send_packet(&packet)?;
    }
    decoder.send_eos()?;
    let frame = decoder.receive_frame()?.expect("no frame decoded");
    Ok((decoder, frame))
}

#[test]
fn h265_output_params_match_the_first_frame() -> Result<()> {
    let data = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/samples/tiny_intra.h265"
    ))?;
    let mut params = VideoCodecParams::new(CodecType::H265);
    params.nal_format = Some(NalFormat::AnnexB);
    let mut decoder = H265Decoder::try_new(&params, &VideoDecoderOptions::default())?;
    assert!(decoder.output_params().is_none());

    decoder.send_packet(&Packet::new(0, data))?;
    decoder.send_eos()?;
    let frame = decoder.receive_frame()?.expect("no frame decoded");
    let info = decoder.output_params().expect("missing output params");

    assert_eq!(info.codec, CodecType::H265);
    assert_eq!((info.width, info.height), (frame.width, frame.height));
    assert_eq!(
        (info.pixfmt, info.bit_depth),
        (frame.pixfmt, frame.bit_depth)
    );
    assert_eq!(info.color_info, frame.color_info);
    Ok(())
}

#[test]
fn vp9_output_params_match_the_first_frame() -> Result<()> {
    let data = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/samples/small_vp9_bt709_limited.ivf"
    ))?;
    let (decoder, frame) = decode_ivf::<Vp9Decoder>(data)?;
    let info = decoder.output_params().expect("missing output params");

    assert_eq!(info.codec, CodecType::VP9);
    assert_eq!((info.width, info.height), (frame.width, frame.height));
    assert_eq!(
        (info.pixfmt, info.bit_depth),
        (frame.pixfmt, frame.bit_depth)
    );
    assert_eq!(info.color_info, frame.color_info);
    assert_eq!(info.max_reorder_frames, Some(0));
    Ok(())
}

#[test]
fn vp8_output_params_match_the_first_frame() -> Result<()> {
    let data = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/samples/test_vp8.ivf"
    ))?;
    let (decoder, frame) = decode_ivf::<Vp8Decoder>(data)?;
    let info = decoder.output_params().expect("missing output params");

    assert_eq!(info.codec, CodecType::VP8);
    assert_eq!((info.width, info.height), (frame.width, frame.height));
    assert_eq!(
        (info.pixfmt, info.bit_depth),
        (frame.pixfmt, frame.bit_depth)
    );
    Ok(())
}
