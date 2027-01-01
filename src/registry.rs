//! `oxideav-core` framework integration: codec registration plus
//! the `Decoder` impl wrapping [`crate::decode_frame`].
//!
//! Compiled only when the default-on `registry` Cargo feature is
//! enabled. Standalone consumers (`default-features = false`) skip
//! this module entirely.

#![cfg(feature = "registry")]

use oxideav_core::{
    CodecCapabilities, CodecId, CodecInfo, CodecParameters, CodecRegistry, CodecTag, Decoder,
    Encoder, Error as CoreError, Frame, Packet, PixelFormat, Result as CoreResult, RuntimeContext,
    SharedPacket, TimeBase, VideoFrame, VideoPlane,
};

use crate::decoder::{DecodedFrame, PixelKind, decode_frame};
use crate::encoder::encode_frame;

/// Canonical codec id. `oxideav-meta::register_all` calls
/// `crate::__oxideav_entry`, which delegates here.
pub const CODEC_ID_STR: &str = "lagarith";

/// Register the Lagarith codec with `reg`.
///
/// The native FOURCC is `LAGS` (`spec/01` §4) — that's the byte
/// sequence the encoder writes to a `BITMAPINFOHEADER`'s
/// `biCompression` field and that the decoder validates against
/// (`spec/01` §5). Registering it here lets the AVI demuxer route a
/// `LAGS` chunk straight through `CodecResolver` without a hand-
/// maintained FourCC table.
pub fn register_codecs(reg: &mut CodecRegistry) {
    let caps = CodecCapabilities::video("lagarith_sw")
        .with_decode()
        .with_encode()
        .with_pixel_formats(vec![
            PixelFormat::Bgra,
            PixelFormat::Bgr24,
            PixelFormat::Yuv420P,
            PixelFormat::Yuyv422,
        ])
        .with_lossless(true)
        .with_intra_only(true);
    reg.register(
        CodecInfo::new(CodecId::new(CODEC_ID_STR))
            .capabilities(caps)
            .decoder(make_decoder)
            .encoder(make_encoder)
            .tags([CodecTag::fourcc(b"LAGS")]),
    );
}

/// Unified entry point invoked by the macro-generated wrapper.
pub fn register(ctx: &mut RuntimeContext) {
    register_codecs(&mut ctx.codecs);
}

// ──────────────────────── Decoder impl ────────────────────────

/// Respect an explicit host format. With no hint, use the first packet
/// to distinguish YV12, YUY2 and raw layouts, defaulting to BGRA for RGB.
pub fn make_decoder(params: &CodecParameters) -> CoreResult<Box<dyn Decoder>> {
    let requested = params.pixel_format.map(host_kind).transpose()?;
    Ok(Box::new(LagarithDecoder {
        params: params.clone(),
        requested,
        resolved: requested,
        pending: None,
        prev: None,
        eof: false,
    }))
}

struct LagarithDecoder {
    params: CodecParameters,
    requested: Option<PixelKind>,
    resolved: Option<PixelKind>,
    pending: Option<SharedPacket>,
    prev: Option<VideoFrame>,
    eof: bool,
}

fn infer_kind(data: &[u8], width: u32, height: u32) -> PixelKind {
    use crate::FrameType;
    match FrameType::from_byte(data[0]) {
        Ok(FrameType::ArithmeticYv12 | FrameType::ReducedResYv12) => PixelKind::Yv12,
        Ok(FrameType::ArithmeticYuy2) => PixelKind::Yuy2,
        Ok(FrameType::Uncompressed) => [PixelKind::Yv12, PixelKind::Yuy2, PixelKind::Bgr24]
            .into_iter()
            .find(|kind| kind.buffer_len(width, height) == data.len() - 1)
            .unwrap_or(PixelKind::Bgra32),
        _ => PixelKind::Bgra32,
    }
}

fn validate_layout(kind: PixelKind, width: u32, height: u32) -> CoreResult<()> {
    if width == 0 || height == 0 || kind.buffer_len(width, height) > isize::MAX as usize {
        return Err(CoreError::invalid(
            "oxideav-lagarith: invalid picture dimensions",
        ));
    }
    if (kind == PixelKind::Yv12 && !height.is_multiple_of(2))
        || (matches!(kind, PixelKind::Yv12 | PixelKind::Yuy2) && !width.is_multiple_of(2))
    {
        return Err(CoreError::invalid(
            "oxideav-lagarith: subsampled dimensions must be even",
        ));
    }
    Ok(())
}

impl Decoder for LagarithDecoder {
    fn codec_id(&self) -> &CodecId {
        &self.params.codec_id
    }

    fn output_params(&self) -> Option<CodecParameters> {
        let mut params = self.params.clone();
        params.pixel_format = Some(match self.resolved? {
            PixelKind::Bgra32 => PixelFormat::Bgra,
            PixelKind::Bgr24 => PixelFormat::Bgr24,
            PixelKind::Yv12 => PixelFormat::Yuv420P,
            PixelKind::Yuy2 => PixelFormat::Yuyv422,
        });
        Some(params)
    }

    fn send_packet(&mut self, packet: &Packet) -> CoreResult<()> {
        self.send_shared_packet(packet.clone().into_shared())
    }

    fn send_shared_packet(&mut self, packet: SharedPacket) -> CoreResult<()> {
        if self.pending.is_some() {
            return Err(CoreError::other(
                "oxideav-lagarith: receive_frame must be called before sending another packet",
            ));
        }
        self.pending = Some(packet);
        Ok(())
    }

    fn receive_frame(&mut self) -> CoreResult<Frame> {
        let Some(pkt) = self.pending.take() else {
            return Err(if self.eof {
                CoreError::Eof
            } else {
                CoreError::NeedMore
            });
        };
        if pkt.data.is_empty() {
            let mut repeat = self.prev.clone().ok_or_else(|| {
                CoreError::invalid("oxideav-lagarith: NULL frame has no predecessor")
            })?;
            repeat.pts = pkt.pts;
            return Ok(Frame::Video(repeat));
        }
        let width = self.params.width.unwrap_or(0);
        let height = self.params.height.unwrap_or(0);
        let kind = self
            .resolved
            .unwrap_or_else(|| infer_kind(&pkt.data, width, height));
        validate_layout(kind, width, height)?;
        let frame = decode_frame(&pkt.data, width, height, kind)
            .map_err(|e| CoreError::invalid(format!("oxideav-lagarith: {e}")))?;
        let video = map_to_video_frame(frame, pkt.pts);
        self.prev = Some(video.clone());
        self.resolved = Some(kind);
        Ok(Frame::Video(video))
    }

    fn flush(&mut self) -> CoreResult<()> {
        self.eof = true;
        Ok(())
    }

    fn reset(&mut self) -> CoreResult<()> {
        self.pending = None;
        self.prev = None;
        self.resolved = self.requested;
        self.eof = false;
        Ok(())
    }
}

fn map_to_video_frame(frame: DecodedFrame, pts: Option<i64>) -> VideoFrame {
    match frame.pixel_kind {
        PixelKind::Bgr24 | PixelKind::Bgra32 => {
            let bpp = if frame.pixel_kind == PixelKind::Bgra32 {
                4
            } else {
                3
            };
            let stride = frame.width as usize * bpp;
            VideoFrame {
                pts,
                planes: vec![VideoPlane {
                    stride,
                    data: frame.pixels,
                }],
            }
        }
        PixelKind::Yv12 => {
            // Keep luma in its original allocation. The host format has
            // U before V, whereas Lagarith's YV12 stores V before U.
            let w = frame.width as usize;
            let n = w * frame.height as usize;
            let mut y = frame.pixels;
            let u = y.split_off(n + n / 4);
            let v = y.split_off(n);
            VideoFrame {
                pts,
                planes: vec![
                    VideoPlane { stride: w, data: y },
                    VideoPlane {
                        stride: w / 2,
                        data: u,
                    },
                    VideoPlane {
                        stride: w / 2,
                        data: v,
                    },
                ],
            }
        }
        PixelKind::Yuy2 => {
            // YUY2: packed `Y0 U Y1 V` macropixels, 2 bytes per pixel
            // — surface as a single packed plane (the most common
            // host integration). Stride is `W * 2` bytes.
            let stride = frame.width as usize * 2;
            VideoFrame {
                pts,
                planes: vec![VideoPlane {
                    stride,
                    data: frame.pixels,
                }],
            }
        }
    }
}

// ──────────────────────── Encoder impl ────────────────────────

/// Map a core [`PixelFormat`] to the Lagarith [`PixelKind`] whose
/// host buffer layout the encoder understands. Returns `None` for
/// formats Lagarith has no frame type for.
///
/// The four supported families are the ones `spec/01` §3 enumerates a
/// frame type for: packed `Bgr24` (types 2/4/5/6), packed `Bgra`
/// (types 8/9), planar `Yuv420P` ≈ YV12 (type 10), and packed
/// `Yuyv422` ≈ YUY2 (type 3). `None` ⇒ the factory rejects the
/// parameter set so a caller gets a clear error instead of a silent
/// mis-encode.
fn pixel_kind_from_format(fmt: PixelFormat) -> Option<PixelKind> {
    match fmt {
        PixelFormat::Bgr24 => Some(PixelKind::Bgr24),
        PixelFormat::Bgra => Some(PixelKind::Bgra32),
        PixelFormat::Yuv420P => Some(PixelKind::Yv12),
        PixelFormat::Yuyv422 => Some(PixelKind::Yuy2),
        _ => None,
    }
}

fn host_kind(fmt: PixelFormat) -> CoreResult<PixelKind> {
    pixel_kind_from_format(fmt).ok_or_else(|| CoreError::invalid(format!(
        "oxideav-lagarith: unsupported pixel format {fmt:?} (supported: Bgr24, Bgra, Yuv420P, Yuyv422)"
    )))
}

/// Direct encoder factory (the dual-API convention's historical
/// endpoint). Builds a boxed [`Encoder`] for `params`; the host pixel
/// format is read from `CodecParameters::pixel_format` (defaulting to
/// BGRA32) and an unsupported format is rejected here. Re-exported as
/// [`crate::make_encoder`].
pub fn make_encoder(params: &CodecParameters) -> CoreResult<Box<dyn Encoder>> {
    let width = params.width.unwrap_or(0);
    let height = params.height.unwrap_or(0);
    let fmt = params.pixel_format.unwrap_or(PixelFormat::Bgra);
    let pixel_kind = host_kind(fmt)?;
    validate_layout(pixel_kind, width, height)?;
    let mut out_params = CodecParameters::video(CodecId::new(CODEC_ID_STR));
    out_params.width = Some(width);
    out_params.height = Some(height);
    out_params.pixel_format = Some(fmt);
    out_params.frame_rate = params.frame_rate;
    out_params.tag = Some(CodecTag::fourcc(b"LAGS"));
    Ok(Box::new(LagarithEncoder {
        codec_id: CodecId::new(CODEC_ID_STR),
        width,
        height,
        pixel_kind,
        out_params,
        pending: None,
        pending_pts: None,
        prev_pixels: None,
        eof: false,
    }))
}

struct LagarithEncoder {
    codec_id: CodecId,
    width: u32,
    height: u32,
    pixel_kind: PixelKind,
    out_params: CodecParameters,
    pending: Option<Vec<u8>>,
    /// PTS of the frame the pending packet was encoded from.
    pending_pts: Option<i64>,
    /// Packed host buffer of the most recently encoded frame.
    /// `send_frame` compares the incoming frame against it and emits
    /// the zero-byte NULL ("JUMP") payload on an exact repeat
    /// (`spec/01` §1.1) — the reference encoder's inter-frame rate
    /// feature: a conformant stateful decoder replays the
    /// predecessor, so duplicate frames (static scenes, capture
    /// overruns) cost 0 payload bytes instead of a full intra frame.
    prev_pixels: Option<Vec<u8>>,
    eof: bool,
}

/// A validated plane, with no requirement for padding on the last row.
struct Rows<'a> {
    bytes: &'a [u8],
    stride: usize,
    width: usize,
}

impl<'a> Rows<'a> {
    fn new(plane: &'a VideoPlane, width: usize, height: usize) -> CoreResult<Self> {
        let stride = plane.stride;
        let len = stride
            .checked_mul(height - 1)
            .and_then(|n| n.checked_add(width));
        let Some(bytes) = len
            .and_then(|n| plane.data.get(..n))
            .filter(|_| stride >= width)
        else {
            return Err(CoreError::invalid(
                "oxideav-lagarith: short plane or stride",
            ));
        };
        Ok(Self {
            bytes,
            stride,
            width,
        })
    }

    fn chunks(&self) -> impl Iterator<Item = &[u8]> {
        let tight = self.stride == self.width;
        let n = if tight { self.bytes.len() } else { self.stride };
        self.bytes
            .chunks(n)
            .map(move |row| if tight { row } else { &row[..self.width] })
    }
}

impl LagarithEncoder {
    /// Order the borrowed host rows as the wire encoder expects. Fast
    /// repeats compare directly with the retained picture before packing.
    fn pack_planes(&self, vf: &VideoFrame) -> CoreResult<Option<Vec<u8>>> {
        let (w, h) = (self.width as usize, self.height as usize);
        let planes = &vf.planes;
        let mut views = [None, None, None];
        if self.pixel_kind == PixelKind::Yv12 {
            expect_planes(vf, 3)?;
            views[0] = Some(Rows::new(&planes[0], w, h)?);
            views[1] = Some(Rows::new(&planes[2], w / 2, h / 2)?);
            views[2] = Some(Rows::new(&planes[1], w / 2, h / 2)?);
        } else {
            expect_planes(vf, 1)?;
            views[0] = Some(Rows::new(
                &planes[0],
                self.pixel_kind.buffer_len(self.width, 1),
                h,
            )?);
        }
        let chunks = || views.iter().flatten().flat_map(Rows::chunks);
        if let Some(prev) = &self.prev_pixels {
            let mut offset = 0;
            if chunks().all(|row| {
                let start = offset;
                offset += row.len();
                prev[start..offset] == *row
            }) {
                return Ok(None);
            }
        }
        let mut buf = Vec::with_capacity(self.pixel_kind.buffer_len(self.width, self.height));
        for row in chunks() {
            buf.extend_from_slice(row);
        }
        Ok(Some(buf))
    }
}

fn expect_planes(vf: &VideoFrame, want: usize) -> CoreResult<()> {
    if vf.planes.len() != want {
        return Err(CoreError::invalid(format!(
            "oxideav-lagarith: encoder expected {want} plane(s), got {}",
            vf.planes.len()
        )));
    }
    Ok(())
}

impl Encoder for LagarithEncoder {
    fn codec_id(&self) -> &CodecId {
        &self.codec_id
    }

    fn output_params(&self) -> &CodecParameters {
        &self.out_params
    }

    fn send_frame(&mut self, frame: &Frame) -> CoreResult<()> {
        if self.pending.is_some() {
            return Err(CoreError::other(
                "oxideav-lagarith: receive_packet must be called before sending another frame",
            ));
        }
        let vf = match frame {
            Frame::Video(v) => v,
            _ => {
                return Err(CoreError::invalid(
                    "oxideav-lagarith: encoder expected a video frame",
                ));
            }
        };
        let bytes = if let Some(pixels) = self.pack_planes(vf)? {
            let b = encode_frame(&pixels, self.width, self.height, self.pixel_kind)
                .map_err(|e| CoreError::invalid(format!("oxideav-lagarith: {e}")))?;
            self.prev_pixels = Some(pixels);
            b
        } else {
            crate::encode_null()
        };
        self.pending = Some(bytes);
        self.pending_pts = vf.pts;
        Ok(())
    }

    fn receive_packet(&mut self) -> CoreResult<Packet> {
        match self.pending.take() {
            // Every non-NULL Lagarith frame is intra-only (the codec
            // is lossless and stateless across frames — `spec/00`),
            // so each non-empty packet is a keyframe. A NULL ("JUMP")
            // packet depends on its predecessor and is NOT a
            // keyframe: a demuxer must not start decode or seek at
            // it. The source frame's PTS is carried through.
            Some(bytes) => {
                let keyframe = !bytes.is_empty();
                let mut pkt = Packet::new(0, TimeBase::new(1, 1), bytes).with_keyframe(keyframe);
                pkt.pts = self.pending_pts.take();
                Ok(pkt)
            }
            None => {
                if self.eof {
                    Err(CoreError::Eof)
                } else {
                    Err(CoreError::NeedMore)
                }
            }
        }
    }

    fn flush(&mut self) -> CoreResult<()> {
        self.eof = true;
        Ok(())
    }
}

// ──────────────────────── tests ────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_core::{CodecId, CodecParameters, MediaType, Packet, ProbeContext, TimeBase};

    #[test]
    fn register_via_runtime_context_installs_codec() {
        let mut ctx = RuntimeContext::new();
        register(&mut ctx);
        let codec_id = CodecId::new(CODEC_ID_STR);
        assert!(ctx.codecs.has_decoder(&codec_id));
    }

    #[test]
    fn register_claims_lags_fourcc() {
        let mut reg = CodecRegistry::new();
        register_codecs(&mut reg);
        let tag = CodecTag::fourcc(b"LAGS");
        let resolved = reg
            .resolve_tag_ref(&ProbeContext::new(&tag))
            .map(|c| c.as_str());
        assert_eq!(resolved, Some(CODEC_ID_STR));
    }

    /// The dual-API direct factory endpoints (`make_decoder` /
    /// `make_encoder`) are usable without the registry, and the codecs
    /// they build round-trip a frame.
    #[test]
    fn direct_factories_roundtrip() {
        use oxideav_core::PixelFormat;
        let (w, h) = (4u32, 4u32);
        let mut params = CodecParameters::video(CodecId::new(CODEC_ID_STR));
        params.media_type = MediaType::Video;
        params.width = Some(w);
        params.height = Some(h);
        params.pixel_format = Some(PixelFormat::Bgra);

        let pixels: Vec<u8> = (0..(w * h * 4)).map(|i| (i * 11 % 251) as u8).collect();

        let mut enc = make_encoder(&params).expect("make_encoder");
        enc.send_frame(&Frame::Video(VideoFrame {
            pts: Some(0),
            planes: vec![VideoPlane {
                stride: (w * 4) as usize,
                data: pixels.clone(),
            }],
        }))
        .unwrap();
        let pkt = enc.receive_packet().unwrap();

        let mut dec = make_decoder(&params).expect("make_decoder");
        dec.send_packet(&pkt).unwrap();
        match dec.receive_frame().unwrap() {
            Frame::Video(v) => assert_eq!(v.planes[0].data, pixels),
            other => panic!("expected video frame, got {other:?}"),
        }
    }

    /// The framework `Decoder` replays a NULL ("JUMP") packet
    /// (zero-byte payload) as the previous frame (`spec/01` §1.1),
    /// matching the stateful standalone `Decoder`.
    #[test]
    fn framework_decoder_replays_null_jump_frame() {
        use oxideav_core::PixelFormat;
        let (w, h) = (4u32, 4u32);
        let pixels: Vec<u8> = (0..(w * h * 4)).map(|i| (i * 13 % 251) as u8).collect();

        let mut ctx = RuntimeContext::new();
        register(&mut ctx);
        let mut params = CodecParameters::video(CodecId::new(CODEC_ID_STR));
        params.media_type = MediaType::Video;
        params.width = Some(w);
        params.height = Some(h);
        params.pixel_format = Some(PixelFormat::Bgra);

        // Encode a real keyframe.
        let mut enc = make_encoder(&params).unwrap();
        enc.send_frame(&Frame::Video(VideoFrame {
            pts: Some(0),
            planes: vec![VideoPlane {
                stride: (w * 4) as usize,
                data: pixels.clone(),
            }],
        }))
        .unwrap();
        let key_pkt = enc.receive_packet().unwrap();

        let mut dec = make_decoder(&params).unwrap();
        // Decode the keyframe.
        dec.send_packet(&key_pkt).unwrap();
        let first = match dec.receive_frame().unwrap() {
            Frame::Video(v) => v.planes[0].data.clone(),
            other => panic!("expected video, got {other:?}"),
        };
        assert_eq!(first, pixels);

        // A NULL ("JUMP") packet (empty payload) replays the keyframe.
        let null_pkt = Packet::new(1, TimeBase::new(1, 30), Vec::new());
        dec.send_packet(&null_pkt).unwrap();
        let replayed = match dec.receive_frame().unwrap() {
            Frame::Video(v) => v.planes[0].data.clone(),
            other => panic!("expected video, got {other:?}"),
        };
        assert_eq!(replayed, pixels, "NULL frame must replay the predecessor");
    }

    /// Round 451: the framework `Encoder` emits the zero-byte NULL
    /// ("JUMP") payload for a frame byte-identical to its
    /// predecessor (`spec/01` §1.1) — non-keyframe, PTS carried
    /// through — and resumes full intra frames when content changes.
    /// The packets decode back losslessly through the framework
    /// `Decoder`'s stateful NULL replay.
    #[test]
    fn framework_encoder_emits_null_jump_on_repeat_frame() {
        use oxideav_core::PixelFormat;
        let (w, h) = (8u32, 6u32);
        let pixels_a: Vec<u8> = (0..(w * h * 4)).map(|i| (i * 17 % 251) as u8).collect();
        let pixels_b: Vec<u8> = pixels_a.iter().map(|&b| b.wrapping_add(3)).collect();

        let mut params = CodecParameters::video(CodecId::new(CODEC_ID_STR));
        params.media_type = MediaType::Video;
        params.width = Some(w);
        params.height = Some(h);
        params.pixel_format = Some(PixelFormat::Bgra);

        let frame = |pixels: &Vec<u8>, pts: i64| {
            Frame::Video(VideoFrame {
                pts: Some(pts),
                planes: vec![VideoPlane {
                    stride: (w * 4) as usize,
                    data: pixels.clone(),
                }],
            })
        };

        let mut enc = make_encoder(&params).unwrap();
        let mut dec = make_decoder(&params).unwrap();
        let mut decoded = Vec::new();
        for (i, src) in [&pixels_a, &pixels_a, &pixels_a, &pixels_b, &pixels_b]
            .into_iter()
            .enumerate()
        {
            enc.send_frame(&frame(src, i as i64)).unwrap();
            let pkt = enc.receive_packet().unwrap();
            assert_eq!(pkt.pts, Some(i as i64), "packet {i} carries the frame PTS");
            let is_repeat = i == 1 || i == 2 || i == 4;
            assert_eq!(
                pkt.data.is_empty(),
                is_repeat,
                "packet {i}: repeat frames are zero-byte NULL payloads"
            );
            assert_eq!(
                pkt.flags.keyframe, !is_repeat,
                "packet {i}: NULL packets must not be keyframes"
            );
            dec.send_packet(&pkt).unwrap();
            match dec.receive_frame().unwrap() {
                Frame::Video(v) => decoded.push(v.planes[0].data.clone()),
                other => panic!("expected video, got {other:?}"),
            }
        }
        assert_eq!(decoded[0], pixels_a);
        assert_eq!(decoded[1], pixels_a);
        assert_eq!(decoded[2], pixels_a);
        assert_eq!(decoded[3], pixels_b);
        assert_eq!(decoded[4], pixels_b);
    }

    #[test]
    fn register_installs_encoder() {
        let mut ctx = RuntimeContext::new();
        register(&mut ctx);
        let codec_id = CodecId::new(CODEC_ID_STR);
        assert!(ctx.codecs.has_encoder(&codec_id));
    }

    /// Round-trip a BGRA32 frame all the way through the framework
    /// `Encoder` → `Decoder` pair and confirm byte-exact recovery.
    #[test]
    fn end_to_end_encode_decode_bgra() {
        use oxideav_core::PixelFormat;
        let (w, h) = (8u32, 4u32);
        // Deterministic gradient content (compresses; not solid).
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                pixels.extend_from_slice(&[
                    (x * 7) as u8,
                    (y * 13) as u8,
                    (x.wrapping_add(y) * 3) as u8,
                    0xff,
                ]);
            }
        }

        let mut ctx = RuntimeContext::new();
        register(&mut ctx);
        let mut params = CodecParameters::video(CodecId::new(CODEC_ID_STR));
        params.media_type = MediaType::Video;
        params.width = Some(w);
        params.height = Some(h);
        params.pixel_format = Some(PixelFormat::Bgra);

        let mut enc = ctx.codecs.first_encoder(&params).expect("first_encoder");
        let vf = VideoFrame {
            pts: Some(0),
            planes: vec![VideoPlane {
                stride: (w * 4) as usize,
                data: pixels.clone(),
            }],
        };
        enc.send_frame(&Frame::Video(vf)).unwrap();
        let pkt = enc.receive_packet().unwrap();
        assert!(pkt.is_keyframe());
        // Second receive without a new frame is NeedMore.
        assert!(matches!(
            enc.receive_packet(),
            Err(oxideav_core::Error::NeedMore)
        ));

        // Decode the produced packet back through the framework.
        let mut dec = ctx.codecs.first_decoder(&params).expect("first_decoder");
        // first_decoder defaults the host format to BGRA32, matching.
        dec.send_packet(&pkt).unwrap();
        let frame = dec.receive_frame().unwrap();
        match frame {
            Frame::Video(v) => {
                assert_eq!(v.planes.len(), 1);
                assert_eq!(v.planes[0].data, pixels);
            }
            other => panic!("expected video frame, got {other:?}"),
        }
    }

    /// YV12 (3-plane) round-trip through the framework encoder, with a
    /// stride-padded luma plane to exercise the `pack_planes`
    /// stride-stripping path.
    #[test]
    fn end_to_end_encode_decode_yv12_padded_stride() {
        use oxideav_core::PixelFormat;
        let (w, h) = (8u32, 4u32);
        let ylen = (w * h) as usize;
        let clen = ylen / 4;
        let y: Vec<u8> = (0..ylen).map(|i| (i * 3 % 251) as u8).collect();
        let v: Vec<u8> = (0..clen).map(|i| (i * 5 % 251) as u8).collect();
        let u: Vec<u8> = (0..clen).map(|i| (i * 7 % 251) as u8).collect();

        let mut ctx = RuntimeContext::new();
        register(&mut ctx);
        let mut params = CodecParameters::video(CodecId::new(CODEC_ID_STR));
        params.media_type = MediaType::Video;
        params.width = Some(w);
        params.height = Some(h);
        params.pixel_format = Some(PixelFormat::Yuv420P);

        let mut enc = ctx.codecs.first_encoder(&params).expect("first_encoder");
        // Pad the luma plane stride by 4 bytes/row; the encoder must
        // strip the padding before encoding.
        let pad = 4usize;
        let mut y_padded = Vec::with_capacity((w as usize + pad) * h as usize);
        for r in 0..h as usize {
            y_padded.extend_from_slice(&y[r * w as usize..(r + 1) * w as usize]);
            y_padded.extend(std::iter::repeat_n(0u8, pad));
        }
        let vf = VideoFrame {
            pts: Some(0),
            planes: vec![
                VideoPlane {
                    stride: w as usize + pad,
                    data: y_padded,
                },
                VideoPlane {
                    stride: (w / 2) as usize,
                    data: u.clone(),
                },
                VideoPlane {
                    stride: (w / 2) as usize,
                    data: v.clone(),
                },
            ],
        };
        enc.send_frame(&Frame::Video(vf)).unwrap();
        let pkt = enc.receive_packet().unwrap();

        let decoded = crate::decode_frame(&pkt.data, w, h, PixelKind::Yv12).unwrap();
        let mut expected = y.clone();
        expected.extend_from_slice(&v);
        expected.extend_from_slice(&u);
        assert_eq!(decoded.pixels, expected);
    }

    /// An unsupported pixel format is rejected at `make_encoder` time
    /// with a clear error rather than a silent mis-encode.
    #[test]
    fn encoder_rejects_unsupported_pixel_format() {
        use oxideav_core::PixelFormat;
        let mut ctx = RuntimeContext::new();
        register(&mut ctx);
        let mut params = CodecParameters::video(CodecId::new(CODEC_ID_STR));
        params.media_type = MediaType::Video;
        params.width = Some(4);
        params.height = Some(4);
        params.pixel_format = Some(PixelFormat::Gray8);
        assert!(ctx.codecs.first_encoder(&params).is_err());
    }

    #[test]
    fn pixel_kind_mapping_is_exhaustive_for_supported() {
        use oxideav_core::PixelFormat;
        assert_eq!(
            pixel_kind_from_format(PixelFormat::Bgr24),
            Some(PixelKind::Bgr24)
        );
        assert_eq!(
            pixel_kind_from_format(PixelFormat::Bgra),
            Some(PixelKind::Bgra32)
        );
        assert_eq!(
            pixel_kind_from_format(PixelFormat::Yuv420P),
            Some(PixelKind::Yv12)
        );
        assert_eq!(
            pixel_kind_from_format(PixelFormat::Yuyv422),
            Some(PixelKind::Yuy2)
        );
        assert_eq!(pixel_kind_from_format(PixelFormat::Gray8), None);
    }

    #[test]
    fn end_to_end_decode_solid_grey() {
        let mut ctx = RuntimeContext::new();
        register(&mut ctx);
        let mut params = CodecParameters::video(CodecId::new(CODEC_ID_STR));
        params.media_type = MediaType::Video;
        params.width = Some(4);
        params.height = Some(2);
        let mut dec = ctx.codecs.first_decoder(&params).expect("first_decoder");
        // Type-5 solid grey, value 0x77.
        let pkt = Packet::new(0, TimeBase::new(1, 30), vec![5, 0x77]);
        dec.send_packet(&pkt).unwrap();
        let frame = dec.receive_frame().unwrap();
        match frame {
            Frame::Video(v) => {
                // 4 wide × 2 high × 4 bpp BGRA = 32 bytes
                assert_eq!(v.planes.len(), 1);
                assert_eq!(v.planes[0].data.len(), 32);
                for chunk in v.planes[0].data.as_chunks::<4>().0 {
                    assert_eq!(chunk, &[0x77, 0x77, 0x77, 0xff]);
                }
            }
            other => panic!("expected video frame, got {other:?}"),
        }
    }
}
