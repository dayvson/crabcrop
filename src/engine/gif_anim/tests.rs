//! The GIF frames composited by rows against the image crate's
//! frame iterator (issue #789): the same frames, delays and
//! failures, item by item, on the repository's GIFs and on
//! animations written here with every disposal method,
//! transparency, global and local palettes, interlacing, and
//! frames inside, across the edge of, past and larger than the
//! logical screen, whole and truncated, under the decode limits
//! and under limits that run out at each charge.

use super::*;
use std::io::Cursor;

/// A xorshift generator, the same on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// One item of a frame iterator, comparable: a frame's
/// position, delay and RGBA screen, or the error's words.
#[derive(Debug, PartialEq)]
enum Item {
    Frame {
        left: u32,
        top: u32,
        delay: (u32, u32),
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
    Error(String),
}

/// The items of `frames` up to and including the first error, as
/// `collect_frames` reads them, and one more after an error, so a
/// difference in what the iterator does next shows too.
fn items(frames: impl Iterator<Item = ImageResult<image::Frame>>) -> Vec<Item> {
    let mut out = Vec::new();
    let mut after_error = false;
    for item in frames.take(400) {
        let failed = item.is_err();
        out.push(match item {
            Ok(frame) => {
                let (left, top, delay) = (frame.left(), frame.top(), frame.delay());
                let buffer = frame.into_buffer();
                Item::Frame {
                    left,
                    top,
                    delay: delay.numer_denom_ms(),
                    width: buffer.width(),
                    height: buffer.height(),
                    pixels: buffer.into_raw(),
                }
            }
            Err(e) => Item::Error(e.to_string()),
        });
        if after_error {
            break;
        }
        after_error = failed;
    }
    out
}

/// The image crate's iterator over `bytes` under `limits`, the
/// way `decode_gif_frames` drove it before issue #789.
fn by_image_crate(bytes: &[u8], limits: &Limits) -> Vec<Item> {
    use image::{AnimationDecoder, ImageDecoder};
    let mut decoder = match image::codecs::gif::GifDecoder::new(Cursor::new(bytes)) {
        Ok(decoder) => decoder,
        Err(e) => return vec![Item::Error(e.to_string())],
    };
    if let Err(e) = decoder.set_limits(limits.clone()) {
        return vec![Item::Error(e.to_string())];
    }
    items(decoder.into_frames())
}

fn by_rows(bytes: &[u8], limits: &Limits) -> Vec<Item> {
    match GifFrames::new(Cursor::new(bytes), limits.clone()) {
        Ok(frames) => items(frames),
        Err(e) => vec![Item::Error(e.to_string())],
    }
}

/// Compare the two over `bytes` under `limits`; the number of
/// frames each produced.
fn assert_same(what: &str, bytes: &[u8], limits: &Limits) -> usize {
    let theirs = by_image_crate(bytes, limits);
    let ours = by_rows(bytes, limits);
    assert_eq!(ours.len(), theirs.len(), "{what}: another number of items");
    for (i, (a, b)) in ours.iter().zip(&theirs).enumerate() {
        assert!(a == b, "{what}: item {i} differs: {a:?} against {b:?}");
    }
    ours.iter()
        .filter(|item| matches!(item, Item::Frame { .. }))
        .count()
}

/// A palette of 2, 4, ... or 256 entries.
fn palette(rng: &mut Rng) -> Vec<u8> {
    let colors = 1 << (1 + rng.below(8));
    (0..colors * 3).map(|_| rng.below(256) as u8).collect()
}

const DISPOSALS: [gif::DisposalMethod; 4] = [
    gif::DisposalMethod::Any,
    gif::DisposalMethod::Keep,
    gif::DisposalMethod::Background,
    gif::DisposalMethod::Previous,
];

/// A random animation on a `width` by `height` screen: each
/// frame at a random place and size (inside, across an edge,
/// past the screen, larger than it, or the whole screen at the
/// origin), with a random disposal method, a transparent index
/// or none, its own palette or the global one, interlaced or
/// not, and indices that may reach past the palette.
fn random_animation(rng: &mut Rng, width: u16, height: u16) -> Vec<u8> {
    let global = palette(rng);
    let mut bytes = Vec::new();
    {
        let mut encoder = gif::Encoder::new(&mut bytes, width, height, &global).unwrap();
        encoder.set_repeat(gif::Repeat::Infinite).unwrap();
        for _ in 0..1 + rng.below(6) {
            let (left, top, w, h) = match rng.below(6) {
                0 => (0, 0, width, height),
                1 => (
                    rng.below(u64::from(width)) as u16,
                    rng.below(u64::from(height)) as u16,
                    1 + rng.below(u64::from(width)) as u16,
                    1 + rng.below(u64::from(height)) as u16,
                ),
                2 => (
                    width.saturating_sub(1 + rng.below(3) as u16),
                    height.saturating_sub(1 + rng.below(3) as u16),
                    2 + rng.below(6) as u16,
                    2 + rng.below(6) as u16,
                ),
                3 => (
                    width + rng.below(3) as u16,
                    rng.below(u64::from(height) + 2) as u16,
                    1 + rng.below(4) as u16,
                    1 + rng.below(4) as u16,
                ),
                4 => (
                    0,
                    0,
                    width + 1 + rng.below(5) as u16,
                    height + rng.below(5) as u16,
                ),
                _ => (rng.below(2) as u16, rng.below(2) as u16, width, height),
            };
            let local = (rng.below(3) == 0).then(|| palette(rng));
            let colors = local.as_ref().unwrap_or(&global).len() / 3;
            let reach = colors as u64 + rng.below(2) * 4;
            let frame = gif::Frame {
                left,
                top,
                width: w,
                height: h,
                delay: rng.below(300) as u16,
                dispose: DISPOSALS[rng.below(4) as usize],
                transparent: (rng.below(3) != 0).then(|| rng.below(reach) as u8),
                interlaced: rng.below(3) == 0,
                palette: local,
                buffer: (0..usize::from(w) * usize::from(h))
                    .map(|_| rng.below(reach.min(256)) as u8)
                    .collect::<Vec<u8>>()
                    .into(),
                ..gif::Frame::default()
            };
            encoder.write_frame(&frame).unwrap();
        }
    }
    bytes
}

/// The limits a GIF decode runs under, and the same with the
/// allocation budget cut to `bytes`.
fn limits_with_alloc(bytes: Option<u64>) -> Limits {
    let mut limits = super::super::decode_limits();
    if let Some(bytes) = bytes {
        limits.max_alloc = Some(bytes);
    }
    limits
}

#[test]
fn the_repository_gifs_decode_to_the_image_crates_frames() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut frames = 0;
    for path in [
        "tests/functional/corpus/anim.gif",
        "fuzz/corpus/decode/gif-anim",
    ] {
        let bytes = std::fs::read(dir.join(path)).unwrap();
        frames += assert_same(path, &bytes, &limits_with_alloc(None));
        // Cut short, at the end of a frame's header or in its data.
        for end in (0..bytes.len()).step_by(bytes.len() / 19 + 1) {
            assert_same(
                &format!("{path} cut at {end}"),
                &bytes[..end],
                &limits_with_alloc(None),
            );
        }
    }
    assert!(frames > 10, "{frames} frames");
}

#[test]
fn random_animations_decode_to_the_image_crates_frames() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let (mut files, mut frames) = (0, 0);
    for (width, height) in [(1, 1), (2, 3), (7, 5), (16, 1), (37, 23), (64, 48)] {
        for _ in 0..60 {
            let bytes = random_animation(&mut rng, width, height);
            frames += assert_same(
                &format!("{width}x{height} #{files}"),
                &bytes,
                &limits_with_alloc(None),
            );
            files += 1;
            // Truncated, which ends the frames with the decoder's
            // error where it stops.
            let end = rng.below(bytes.len() as u64) as usize;
            assert_same(
                &format!("{width}x{height} #{files} cut at {end}"),
                &bytes[..end],
                &limits_with_alloc(None),
            );
        }
    }
    assert!(frames > 1000, "{frames} frames over {files} files");
}

#[test]
fn every_allocation_charge_fails_as_the_image_crates_does() {
    // Under an allocation budget that runs out at the screen, at
    // a frame's own buffer or at the composited screen, of the
    // first frame or a later one, the frames come and then the
    // same error, at the same frame.
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut errors = 0;
    for _ in 0..80 {
        let bytes = random_animation(&mut rng, 37, 23);
        let screen = 37 * 23 * 4;
        for budget in [
            0,
            screen - 1,
            screen,
            screen + 64,
            2 * screen - 1,
            2 * screen,
            3 * screen,
            4 * screen,
        ] {
            let theirs = by_image_crate(&bytes, &limits_with_alloc(Some(budget)));
            errors += theirs
                .iter()
                .filter(|item| matches!(item, Item::Error(_)))
                .count();
            assert_same(
                &format!("budget {budget}"),
                &bytes,
                &limits_with_alloc(Some(budget)),
            );
        }
    }
    assert!(errors > 100, "{errors} errors");
}

#[test]
fn a_screen_past_the_decode_dimension_is_refused_as_the_image_crate_refuses_it() {
    for (width, height) in [(16385, 1), (1, 16385), (20000, 20000)] {
        let mut bytes = Vec::new();
        {
            let mut encoder =
                gif::Encoder::new(&mut bytes, width, height, &[0, 0, 0, 255, 255, 255]).unwrap();
            let frame = gif::Frame {
                width: 1,
                height: 1,
                buffer: vec![1].into(),
                ..gif::Frame::default()
            };
            encoder.write_frame(&frame).unwrap();
        }
        let ours = by_rows(&bytes, &limits_with_alloc(None));
        assert!(matches!(ours.as_slice(), [Item::Error(_)]), "{ours:?}");
        assert_same(
            &format!("{width}x{height}"),
            &bytes,
            &limits_with_alloc(None),
        );
    }
}

#[test]
fn each_disposal_method_leaves_the_screen_as_the_image_crate_leaves_it() {
    // Three frames on a 6x4 screen: an opaque one over all of it,
    // a frame in the middle with a transparent pixel, disposed of
    // by each method in turn, and a frame across the right edge
    // that shows what the second one left.
    let colors = [0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255];
    for dispose in DISPOSALS {
        let mut bytes = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut bytes, 6, 4, &colors).unwrap();
            let frames = [
                (0, 0, 6, 4, vec![1; 24], None, gif::DisposalMethod::Keep),
                (2, 1, 2, 2, vec![2, 0, 3, 2], Some(0), dispose),
                (4, 0, 4, 4, vec![0; 16], Some(0), gif::DisposalMethod::Keep),
            ];
            for (left, top, width, height, buffer, transparent, dispose) in frames {
                let frame = gif::Frame {
                    left,
                    top,
                    width,
                    height,
                    transparent,
                    dispose,
                    buffer: buffer.into(),
                    ..gif::Frame::default()
                };
                encoder.write_frame(&frame).unwrap();
            }
        }
        assert_eq!(
            assert_same(&format!("{dispose:?}"), &bytes, &limits_with_alloc(None)),
            3
        );
    }
}

#[test]
fn frame_headers_at_the_ends_of_their_fields_decode_as_the_image_crates_frames() {
    // The frame header's offsets and sides are 16 bits each, and the
    // gif crate takes any of them: offsets of 65535, sides of 0, of
    // the decode dimension and past it, and frames far past or far
    // larger than screens of no pixels, one pixel and one row or
    // column at the decode dimension. The rows composited stay
    // inside the frame and the screen: the same frames or the same
    // error, and no panic. Frames whose pixels fit in a test are
    // written whole; larger ones carry one pixel of data and reach
    // the limits, the gif crate's memory limit or its end of data.
    let screens: [(u16, u16); 7] = [
        (0, 0),
        (0, 5),
        (5, 0),
        (1, 1),
        (5, 5),
        (16384, 1),
        (1, 16384),
    ];
    let whole: [(u16, u16, u16, u16); 21] = [
        (0, 0, 0, 0),
        (0, 0, 0, 5),
        (0, 0, 5, 0),
        (3, 3, 0, 0),
        (65535, 65535, 0, 0),
        (65535, 65535, 1, 1),
        (65534, 0, 2, 1),
        (0, 65534, 1, 2),
        (65535, 0, 16384, 1),
        (0, 65535, 1, 16384),
        (16383, 0, 16384, 1),
        (0, 16383, 1, 16384),
        (4, 4, 16384, 1),
        (0, 0, 16384, 1),
        (0, 0, 1, 16384),
        (1, 1, 2, 2),
        (0, 0, 5, 5),
        (0, 0, 1, 1),
        // Sides past the decode dimension, which the limits refuse
        // before the frame decodes.
        (0, 0, 16385, 1),
        (0, 0, 65535, 1),
        (65535, 0, 65535, 1),
    ];
    let short: [(u16, u16, u16, u16); 5] = [
        (0, 0, 65535, 65535),
        (65535, 65535, 65535, 65535),
        (0, 0, 8192, 8192),
        (0, 0, 1000, 1000),
        (65000, 1, 1000, 1000),
    ];
    let colors = [0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255];
    let one_pixel = {
        let mut frame = gif::Frame {
            width: 1,
            height: 1,
            buffer: vec![2].into(),
            ..gif::Frame::default()
        };
        frame.make_lzw_pre_encoded();
        frame.buffer
    };
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let (mut files, mut frames, mut composited) = (0, 0, 0);
    for (width, height) in screens {
        for (i, &(left, top, w, h)) in whole.iter().chain(&short).enumerate() {
            let is_whole = i < whole.len();
            for dispose in DISPOSALS {
                let mut bytes = Vec::new();
                {
                    let mut encoder =
                        gif::Encoder::new(&mut bytes, width, height, &colors).unwrap();
                    // A screen of colour 1, the frame under test, then
                    // a frame at the origin that shows what it left.
                    let ground = gif::Frame {
                        width,
                        height,
                        buffer: vec![1; usize::from(width) * usize::from(height)].into(),
                        ..gif::Frame::default()
                    };
                    encoder.write_frame(&ground).unwrap();
                    let transparent = (rng.below(2) == 0).then_some(0);
                    let mut frame = gif::Frame {
                        left,
                        top,
                        width: w,
                        height: h,
                        dispose,
                        transparent,
                        interlaced: rng.below(3) == 0,
                        delay: rng.below(300) as u16,
                        ..gif::Frame::default()
                    };
                    if is_whole {
                        frame.buffer = (0..usize::from(w) * usize::from(h))
                            .map(|_| rng.below(4) as u8)
                            .collect::<Vec<u8>>()
                            .into();
                        encoder.write_frame(&frame).unwrap();
                    } else {
                        frame.buffer = one_pixel.clone();
                        encoder.write_lzw_pre_encoded_frame(&frame).unwrap();
                    }
                    let last = gif::Frame {
                        width: 2,
                        height: 2,
                        transparent: Some(0),
                        buffer: vec![0, 3, 0, 0].into(),
                        ..gif::Frame::default()
                    };
                    encoder.write_frame(&last).unwrap();
                }
                let got = assert_same(
                    &format!("{width}x{height} screen, frame {w}x{h} at {left},{top}, {dispose:?}"),
                    &bytes,
                    &limits_with_alloc(None),
                );
                if got > 1 {
                    composited += 1;
                }
                frames += got;
                files += 1;
            }
        }
    }
    assert_eq!(files, 7 * 26 * 4);
    // The frame under test reached the screen in this many files.
    assert!(
        composited > 250,
        "{composited} of {files} files, {frames} frames"
    );
    eprintln!("{composited} of {files} files composited the frame under test, {frames} frames");
}
