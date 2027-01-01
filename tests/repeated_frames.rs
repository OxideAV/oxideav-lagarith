//! Reproducible timing for the registry encoder's repeated-frame path.
//! Run with `cargo test --release --test repeated_frames -- --ignored --nocapture`.
#![cfg(feature = "registry")]

use oxideav_core::{CodecId, CodecParameters, Frame, PixelFormat, VideoFrame, VideoPlane};
use oxideav_lagarith::{CODEC_ID_STR, make_encoder};
use std::hint::black_box;
use std::time::Instant;

#[test]
#[ignore = "wall-clock measurement"]
fn repeated_hd_frames() {
    let (w, h) = (1920usize, 1080usize);
    for format in [PixelFormat::Bgra, PixelFormat::Yuv420P] {
        for padding in [0, 64] {
            let mut params = CodecParameters::video(CodecId::new(CODEC_ID_STR));
            params.width = Some(w as u32);
            params.height = Some(h as u32);
            params.pixel_format = Some(format);
            let planes = (0..format.plane_count())
                .map(|index| {
                    let stride = format.plane_row_bytes(index, w as u32).unwrap() + padding;
                    let rows = if index == 0 { h } else { h / 2 };
                    VideoPlane {
                        stride,
                        data: vec![(index * 31 + 64) as u8; stride * rows],
                    }
                })
                .collect();
            let input = Frame::Video(VideoFrame { pts: None, planes });
            let mut encoder = make_encoder(&params).unwrap();
            encoder.send_frame(&input).unwrap();
            assert!(!encoder.receive_packet().unwrap().data.is_empty());
            let mut runs = [0u128; 7];
            for t in &mut runs {
                let start = Instant::now();
                for _ in 0..60 {
                    encoder.send_frame(black_box(&input)).unwrap();
                    assert!(black_box(encoder.receive_packet().unwrap()).data.is_empty());
                }
                *t = start.elapsed().as_nanos() / 60;
            }
            runs.sort_unstable();
            eprintln!("{format:?} padding={padding} median {} ns", runs[3]);
        }
    }
}
