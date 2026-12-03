//! A frame resampled in its stored orientation (issue #805),
//! held byte for byte against the frame turned upright first:
//! the resample itself, over every EXIF orientation, every 8-bit
//! layout, whole frames and windows, and targets up and down;
//! and whole renders whose first operation reads the frame so,
//! against the same renders with the frame turned before the
//! chain runs ([`TURN_FIRST`]), which is what every render did
//! before.

use super::*;

/// A small xorshift generator: the cases are the same on every
/// run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A value from `low` to `high`, both included.
    fn range(&mut self, low: u32, high: u32) -> u32 {
        low + (self.next() % u64::from(high - low + 1)) as u32
    }
}

/// A frame of noise in one of the four 8-bit layouts: gray, gray
/// with alpha, RGB and RGBA. The alpha samples are noise too, so
/// they take every value, 0 and 255 among them.
fn noise(layout: usize, width: u32, height: u32, seed: u64) -> DynamicImage {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let channels = layout + 1;
    let raw: Vec<u8> = (0..width as usize * height as usize * channels)
        .map(|_| rng.next() as u8)
        .collect();
    match layout {
        0 => DynamicImage::ImageLuma8(image::GrayImage::from_raw(width, height, raw).unwrap()),
        1 => {
            DynamicImage::ImageLumaA8(image::GrayAlphaImage::from_raw(width, height, raw).unwrap())
        }
        2 => DynamicImage::ImageRgb8(image::RgbImage::from_raw(width, height, raw).unwrap()),
        _ => DynamicImage::ImageRgba8(image::RgbaImage::from_raw(width, height, raw).unwrap()),
    }
}

/// What a resize of a frame with a pending EXIF orientation made
/// before issue #805: the frame turned upright, then all of it,
/// or the window, resampled.
fn turned_first(
    img: DynamicImage,
    orientation: u32,
    window: Option<Window>,
    w: u32,
    h: u32,
) -> DynamicImage {
    let upright = apply_orientation(img, orientation);
    match window {
        Some(window) => resize_lanczos3_cut(upright, window, w, h),
        None => resize_lanczos3_owned(upright, w, h),
    }
}

/// Assert that two images are the same: size, layout and bytes.
fn assert_same(got: &DynamicImage, expected: &DynamicImage, case: &str) {
    assert_eq!(
        (got.width(), got.height(), got.color()),
        (expected.width(), expected.height(), expected.color()),
        "{case}"
    );
    assert!(
        got.as_bytes() == expected.as_bytes(),
        "{case}: the bytes differ"
    );
}

#[test]
fn unturned_resamples_match_turning_first() {
    let mut rng = Rng(0x0805);
    let sizes = [
        (1, 1),
        (1, 9),
        (9, 1),
        (2, 3),
        (15, 17),
        (67, 45),
        (128, 96),
        (301, 7),
    ];
    let (mut cases, mut unturned) = (0, 0);
    for layout in 0..4 {
        for (index, &(sw, sh)) in sizes.iter().enumerate() {
            let img = noise(layout, sw, sh, (layout * sizes.len() + index) as u64 + 1);
            for orientation in 1..=8 {
                let (uw, uh) = upright((sw, sh), orientation);
                for pick in 0..3 {
                    // The whole frame, then two windows of it.
                    let window = (pick > 0).then(|| {
                        let (ww, wh) = (rng.range(1, uw), rng.range(1, uh));
                        (rng.range(0, uw - ww), rng.range(0, uh - wh), ww, wh)
                    });
                    let (ww, wh) = window.map_or((uw, uh), |(_, _, w, h)| (w, h));
                    let targets = [
                        (ww * 2 + 1, wh * 3 / 2 + 1),
                        ((ww / 3).max(1), (wh / 2).max(1)),
                        (rng.range(1, ww * 2), rng.range(1, wh * 2)),
                        (ww, (wh / 2).max(1)),
                        ((ww / 2).max(1), wh),
                        (ww + 1, wh),
                    ];
                    for (w, h) in targets {
                        if (w, h) == (ww, wh) {
                            continue;
                        }
                        let case = format!(
                            "layout {layout}, {sw}x{sh}, orientation {orientation}, \
                             window {window:?}, to {w}x{h}"
                        );
                        let expected = turned_first(img.clone(), orientation, window, w, h);
                        let before = UNTURNED_READS.get();
                        let got = resize_lanczos3_unturned(img.clone(), orientation, window, w, h);
                        let read = UNTURNED_READS.get() > before;
                        assert_same(&got, &expected, &case);
                        // Every turn reads the stored frame, but
                        // where that would hold more than turning
                        // it first.
                        let takes = orientation != 1
                            && unturned_holds_less(orientation, (sw, sh), (ww, wh), (w, h));
                        assert_eq!(read, takes, "{case}: read unturned {read}");
                        cases += 1;
                        unturned += usize::from(read);
                    }
                }
            }
        }
    }
    eprintln!("{cases} resizes, {unturned} of them read the frame unturned");
    assert!(cases > 2000, "{cases} cases");
}

/// Frames past the size where a mirror of the stored frame runs
/// in bands over threads (three million bytes), each orientation
/// that mirrors it, all of it and a window.
#[test]
fn unturned_resamples_of_large_frames_match_turning_first() {
    // 1100x1000 RGB8: 3.3 million bytes.
    let img = noise(2, 1100, 1000, 805);
    for orientation in [3, 4, 7, 8] {
        for (window, (w, h)) in [(None, (310, 290)), (Some((100, 50, 700, 900)), (240, 330))] {
            let case = format!("orientation {orientation}, window {window:?}, to {w}x{h}");
            let expected = turned_first(img.clone(), orientation, window, w, h);
            let before = UNTURNED_READS.get();
            let got = resize_lanczos3_unturned(img.clone(), orientation, window, w, h);
            assert_eq!(UNTURNED_READS.get(), before + 1, "{case}");
            assert_same(&got, &expected, &case);
        }
    }
}

/// Should the backend refuse a pass, the stored frame is put back
/// as it came and turned upright, and the plain path resamples
/// it: the same bytes. No input reaches this branch, so a test
/// forces it ([`CONVOLVE_REFUSES`]). A frame with alpha is divided
/// back to within the premultiply's rounding, which keeps an
/// opaque frame exact, so the frames here are opaque.
#[test]
fn a_refused_unturned_resample_turns_the_frame_first() {
    let opaque = |layout: usize| {
        let mut img = noise(layout, 37, 23, layout as u64 + 7);
        let channels = layout + 1;
        if layout % 2 == 1 {
            let raw: &mut [u8] = match &mut img {
                DynamicImage::ImageLumaA8(i) => i,
                DynamicImage::ImageRgba8(i) => i,
                _ => unreachable!(),
            };
            for px in raw.chunks_exact_mut(channels) {
                px[channels - 1] = u8::MAX;
            }
        }
        img
    };
    for layout in 0..4 {
        let img = opaque(layout);
        for orientation in 2..=8 {
            let (uw, uh) = upright((37, 23), orientation);
            for window in [None, Some((3, 2, uw - 5, uh - 4))] {
                let case = format!("layout {layout}, orientation {orientation}, window {window:?}");
                let expected = turned_first(img.clone(), orientation, window, 13, 9);
                CONVOLVE_REFUSES.set(true);
                let before = UNTURNED_READS.get();
                let got = resize_lanczos3_unturned(img.clone(), orientation, window, 13, 9);
                let read = UNTURNED_READS.get() > before;
                CONVOLVE_REFUSES.set(false);
                assert!(!read, "{case}: the refusal was not taken");
                assert_same(&got, &expected, &case);
            }
        }
    }
}

/// `img` encoded as a JPEG at quality 95, with an EXIF segment
/// carrying `orientation` spliced in after SOI, as a camera
/// writes it.
fn jpeg_with(img: &DynamicImage, orientation: u16) -> Vec<u8> {
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95)
        .encode_image(img)
        .unwrap();
    let mut app1 = b"Exif\0\0".to_vec();
    app1.extend_from_slice(&orientation_tiff(orientation));
    let mut segment = vec![0xFF, 0xE1];
    segment.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
    segment.extend_from_slice(&app1);
    [&jpeg[..2], &segment, &jpeg[2..]].concat()
}

/// `img` encoded as a PNG, with an eXIf chunk carrying
/// `orientation` after IHDR.
fn png_with(img: &DynamicImage, orientation: u16) -> Vec<u8> {
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let tiff = orientation_tiff(orientation);
    let mut chunk = (tiff.len() as u32).to_be_bytes().to_vec();
    chunk.extend_from_slice(b"eXIf");
    chunk.extend_from_slice(&tiff);
    let mut crc = crc32fast::Hasher::new();
    crc.update(b"eXIf");
    crc.update(&tiff);
    chunk.extend_from_slice(&crc.finalize().to_be_bytes());
    // The signature and the IHDR chunk (13 bytes of data).
    let after_ihdr = 8 + 8 + 13 + 4;
    [&png[..after_ihdr], &chunk, &png[after_ihdr..]].concat()
}

/// A big-endian TIFF whose one IFD entry is the EXIF orientation.
pub(super) fn orientation_tiff(orientation: u16) -> Vec<u8> {
    let mut tiff = b"MM\0\x2a".to_vec();
    tiff.extend_from_slice(&8u32.to_be_bytes());
    tiff.extend_from_slice(&1u16.to_be_bytes());
    tiff.extend_from_slice(&0x0112u16.to_be_bytes());
    tiff.extend_from_slice(&3u16.to_be_bytes());
    tiff.extend_from_slice(&1u32.to_be_bytes());
    tiff.extend_from_slice(&orientation.to_be_bytes());
    tiff.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    tiff
}

/// What a render of `bytes` through `remainder` answers: the
/// encoded bytes, the output and source sizes and the format, or
/// the error. With `turn_first` the frame is turned upright
/// before the chain runs, as every render did before issue #805.
type Answer = Result<(Vec<u8>, (u32, u32), (u32, u32), ImageFormat), String>;

fn render(bytes: &[u8], remainder: &str, turn_first: bool) -> Answer {
    let ops = crate::url::parse_operations(&format!("{remainder}/https://example.com/a.jpg"))
        .unwrap_or_else(|e| panic!("{remainder}: {e:?}"))
        .0;
    TURN_FIRST.set(turn_first);
    let out = Engine.process(bytes, &ops);
    TURN_FIRST.set(false);
    out.map(|p| {
        (
            p.bytes,
            (p.width, p.height),
            (p.source_width, p.source_height),
            p.format,
        )
    })
    .map_err(|e| format!("{e:?}"))
}

/// Every render here against the same render with the frame
/// turned upright first: JPEG and PNG sources in every layout a
/// decode hands on (16-bit included, which a PNG output keeps and
/// a JPEG one narrows), every EXIF orientation, and the first
/// operations that read the frame unturned (resizes, flips,
/// fit-ins, pads, fixed-alignment crops, with `no_upscale` and a
/// DPR factor) beside ones that turn it first (smart crops,
/// blurred pads, a crop-rect, a filter). The output bytes, the
/// output size, the source size the response reports and the
/// format are all the same.
#[test]
fn renders_match_turning_the_frame_first() {
    let smooth = |width: u32, height: u32| {
        DynamicImage::ImageRgb8(image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x * 3) as u8, (y * 4) as u8, ((x * y) % 251) as u8])
        }))
    };
    let base = smooth(75, 53);
    let rgba = {
        let mut rgba = base.to_rgba8();
        for (x, y, px) in rgba.enumerate_pixels_mut() {
            px[3] = ((x * 7 + y * 5) % 256) as u8;
        }
        DynamicImage::ImageRgba8(rgba)
    };
    type Source = (
        &'static str,
        fn(&DynamicImage, u16) -> Vec<u8>,
        DynamicImage,
    );
    let sources: [Source; 7] = [
        ("jpeg rgb", jpeg_with, base.clone()),
        (
            "jpeg gray",
            jpeg_with,
            DynamicImage::ImageLuma8(base.to_luma8()),
        ),
        ("png rgb", png_with, base.clone()),
        ("png rgba", png_with, rgba.clone()),
        (
            "png gray alpha",
            png_with,
            DynamicImage::ImageLumaA8(rgba.to_luma_alpha8()),
        ),
        (
            "png gray",
            png_with,
            DynamicImage::ImageLuma8(base.to_luma8()),
        ),
        (
            "png rgb16",
            png_with,
            DynamicImage::ImageRgb16(base.to_rgb16()),
        ),
    ];
    let remainders = [
        "40x0",
        "0x30",
        "120x0",
        "20x0",
        "-40x-30",
        "40x30",
        "origx30",
        "75x53",
        "53x75",
        "40x0/filters:format(png)",
        "40x0/filters:format(jpeg)",
        "40x0/filters:rotate(90)",
        "fit-in:40x40",
        "fit-in:200x200",
        "fit-in:40x60:adaptive",
        "fit-in:200x200/filters:no_upscale",
        "fit-in:40x40/filters:dpr(2)",
        "fit-in:0x0",
        "crop:40x40",
        "crop:60x20:top",
        "crop:20x60:left",
        "crop:30x40:bottom-right",
        "crop:75x53",
        "crop:150x106",
        "crop:120x40:bottom/filters:no_upscale",
        "crop:20x20:smart",
        "pad:60x60",
        "pad:60x60:ff8000",
        "pad:90x30/filters:format(png)",
        "pad:60x60:blur",
        "crop-rect:10x5:50x45/40x0",
        "focal:10x5:30x25/crop:40x40",
        "filters:format(png)",
    ];
    let (mut renders, mut unturned) = (0, 0);
    for (name, encode, img) in &sources {
        for orientation in 1..=8 {
            let bytes = encode(img, orientation);
            for remainder in remainders {
                let case = format!("{name}, orientation {orientation}, {remainder}");
                let turned = render(&bytes, remainder, true);
                let before = UNTURNED_READS.get();
                let ours = render(&bytes, remainder, false);
                unturned += usize::from(UNTURNED_READS.get() > before);
                renders += 1;
                match (&ours, &turned) {
                    (Ok(a), Ok(b)) => {
                        assert_eq!((a.1, a.2, a.3), (b.1, b.2, b.3), "{case}");
                        assert!(a.0 == b.0, "{case}: the bytes differ");
                    }
                    _ => assert_eq!(ours, turned, "{case}"),
                }
            }
        }
    }
    eprintln!("{renders} renders, {unturned} of them read the frame unturned");
    assert!(
        unturned > renders / 4,
        "{unturned} of {renders} read the frame unturned"
    );
}
