//! Frame layout and state at the standalone / framework boundary.
#![cfg(feature = "registry")]

use oxideav_core::{
    CodecId, CodecParameters, Error, Frame, Packet, PixelFormat, TimeBase, VideoFrame, VideoPlane,
};
use oxideav_lagarith::{CODEC_ID_STR, make_decoder, make_encoder};

fn params(format: Option<PixelFormat>) -> CodecParameters {
    let mut p = CodecParameters::video(CodecId::new(CODEC_ID_STR));
    p.width = Some(32);
    p.height = Some(16);
    p.pixel_format = format;
    p
}

fn image(format: PixelFormat, pad: u8) -> Frame {
    let planes = (0..format.plane_count())
        .map(|i| {
            let row = format.plane_row_bytes(i, 32).unwrap();
            let h = if i == 0 { 16 } else { 8 };
            let stride = row + 5;
            // No trailing padding after the last visible row.
            let mut data = vec![pad; stride * (h - 1) + row];
            for (y, bytes) in data.chunks_mut(stride).enumerate() {
                for (x, byte) in bytes[..row].iter_mut().enumerate() {
                    *byte = (i * 67 + x + 2 * y) as u8;
                }
            }
            VideoPlane { stride, data }
        })
        .collect();
    Frame::Video(VideoFrame {
        pts: Some(8),
        planes,
    })
}

fn check_frame(frame: Frame, format: PixelFormat, pts: i64) {
    let Frame::Video(v) = frame else { panic!() };
    let Frame::Video(original) = image(format, 0) else {
        panic!()
    };
    assert_eq!(v.pts, Some(pts));
    assert_eq!(v.planes.len(), original.planes.len());
    for (actual, input) in v.planes.iter().zip(original.planes.iter()) {
        let tight: Vec<u8> = input
            .data
            .chunks(input.stride)
            .flat_map(|chunk| &chunk[..input.stride - 5])
            .copied()
            .collect();
        assert_eq!(actual.stride, input.stride - 5);
        assert_eq!(actual.data, tight);
    }
}

#[test]
fn shared_packets_padded_planes_and_jumps_round_trip_in_all_layouts() {
    use PixelFormat::*;
    for fmt in [Bgr24, Bgra, Yuv420P, Yuyv422] {
        let p = params(Some(fmt));
        let mut enc = make_encoder(&p).unwrap();
        enc.send_frame(&image(fmt, 10)).unwrap();
        let key = enc.receive_packet().unwrap().into_shared();
        let mut dec = make_decoder(enc.output_params()).unwrap();
        assert_eq!(dec.output_params().unwrap().pixel_format, Some(fmt));
        dec.send_shared_packet(key.clone()).unwrap();
        check_frame(dec.receive_frame().unwrap(), fmt, 8);
        enc.send_frame(&image(fmt, 255)).unwrap();
        let jump = enc.receive_packet().unwrap().with_pts(9);
        assert!(jump.data.is_empty());
        dec.send_packet(&jump).unwrap();
        check_frame(dec.receive_frame().unwrap(), fmt, 9);
        dec.flush().unwrap();
        assert!(matches!(dec.receive_frame(), Err(Error::Eof)));
        dec.reset().unwrap();
        assert!(matches!(dec.receive_frame(), Err(Error::NeedMore)));
        dec.send_packet(&jump).unwrap();
        assert!(dec.receive_frame().is_err());
        dec.send_shared_packet(key).unwrap();
        check_frame(dec.receive_frame().unwrap(), fmt, 8);
        let Frame::Video(mut changed) = image(fmt, 10) else {
            panic!()
        };
        *changed.planes.last_mut().unwrap().data.last_mut().unwrap() ^= 1;
        enc.send_frame(&Frame::Video(changed)).unwrap();
        assert!(!enc.receive_packet().unwrap().data.is_empty());
    }
}

#[test]
fn unhinted_stream_resolves_native_layout_and_reset_forgets_it() {
    use PixelFormat::*;
    let mut dec = make_decoder(&params(None)).unwrap();
    for fmt in [Yuv420P, Yuyv422, Bgra] {
        let mut enc = make_encoder(&params(Some(fmt))).unwrap();
        enc.send_frame(&image(fmt, 0)).unwrap();
        let key = enc.receive_packet().unwrap();
        assert!(dec.output_params().is_none());
        dec.send_packet(&key).unwrap();
        check_frame(dec.receive_frame().unwrap(), fmt, 8);
        assert_eq!(dec.output_params().unwrap().pixel_format, Some(fmt));
        dec.send_packet(&key).unwrap();
        dec.reset().unwrap();
        assert!(matches!(dec.receive_frame(), Err(Error::NeedMore)));
    }
}

#[test]
fn raw_yv12_orders_chroma_once() {
    let data: Vec<_> = [vec![1u8], vec![43; 512], vec![197; 128], vec![65; 128]].concat();
    let mut dec = make_decoder(&params(None)).unwrap();
    dec.send_packet(&Packet::new(0, TimeBase::new(1, 25), data))
        .unwrap();
    let Frame::Video(frame) = dec.receive_frame().unwrap() else {
        panic!()
    };
    assert_eq!(frame.planes[1].data, [65; 128]);
    assert_eq!(frame.planes[2].data, [197; 128]);
}

#[test]
fn invalid_subsampling_and_short_rows_are_errors() {
    for fmt in [PixelFormat::Yuv420P, PixelFormat::Yuyv422] {
        let mut p = params(Some(fmt));
        p.width = Some(31);
        assert!(make_encoder(&p).is_err());
        let mut enc = make_encoder(&params(Some(fmt))).unwrap();
        let Frame::Video(mut bad) = image(fmt, 0) else {
            panic!()
        };
        bad.planes[0].stride = usize::MAX;
        assert!(enc.send_frame(&Frame::Video(bad)).is_err());
    }
}
