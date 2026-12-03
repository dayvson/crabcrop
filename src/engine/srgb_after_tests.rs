//! Issue #813: a source's conversion to sRGB waits for the
//! chain's first resample where that resample leaves fewer
//! pixels to convert, and keeps its place before the chain for
//! every other source and request.

use super::*;

/// A `w` by `h` picture of saturated color with detail: the
/// content the two orders part furthest on, since the
/// conversion clips the colors past sRGB's gamut and the
/// resample mixes them with their neighbors.
fn picture(w: u32, h: u32) -> DynamicImage {
    DynamicImage::ImageRgb8(image::RgbImage::from_fn(w, h, |x, y| {
        let level = ((x * 37 + y * 23) % 256) as u8;
        match (x / 7 + y / 5) % 6 {
            0 => image::Rgb([255, level / 4, 0]),
            1 => image::Rgb([0, 255, level]),
            2 => image::Rgb([level / 3, 0, 255]),
            3 => image::Rgb([255, 255, level / 2]),
            4 => image::Rgb([level, 0, 0]),
            _ => image::Rgb([30, level, 220]),
        }
    }))
}

fn display_p3() -> Vec<u8> {
    moxcms::ColorProfile::new_display_p3().encode().unwrap()
}

fn adobe_rgb() -> Vec<u8> {
    moxcms::ColorProfile::new_adobe_rgb().encode().unwrap()
}

fn png(img: &DynamicImage) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
    buf.into_inner()
}

/// `img` as a PNG carrying `icc`.
fn tagged(img: &DynamicImage, icc: &[u8]) -> Vec<u8> {
    crate::color::inject_png(
        &png(img),
        Some(icc),
        &crate::color::SourceMeta::default(),
        false,
    )
}

fn ops_of(remainder: &str) -> Vec<Operation> {
    crate::url::parse_operations(&format!("{remainder}/https://example.com/a.png"))
        .unwrap_or_else(|e| panic!("{remainder}: {e:?}"))
        .0
}

fn render(bytes: &[u8], remainder: &str) -> ProcessedImage {
    Engine
        .process(bytes, &ops_of(remainder))
        .unwrap_or_else(|e| panic!("{remainder}: {e:?}"))
}

fn pixels(bytes: &[u8], remainder: &str) -> DynamicImage {
    image::load_from_memory(&render(bytes, remainder).bytes).unwrap()
}

/// The render of `remainder` with the conversion before the
/// chain, where it ran for every source before: the chain on
/// the converted frame.
fn converted_first(img: &DynamicImage, icc: &[u8], remainder: &str) -> ProcessedImage {
    render(
        &png(&crate::color::convert_to_srgb(img.clone(), icc)),
        remainder,
    )
}

/// The pixels of `remainder`, a single resample, with the
/// conversion after it: the resample of the unconverted
/// pixels, converted.
fn converted_after(img: &DynamicImage, icc: &[u8], remainder: &str) -> DynamicImage {
    crate::color::convert_to_srgb(pixels(&png(img), remainder), icc)
}

#[test]
fn a_first_resample_that_shrinks_the_frame_converts_after_it() {
    let img = picture(120, 80);
    for (name, icc) in [("p3", display_p3()), ("adobe", adobe_rgb())] {
        let source = tagged(&img, &icc);
        for remainder in [
            "40x0",
            "0x30",
            "40x40",
            "fit-in:50x50",
            "crop:30x30",
            "crop:30x20:top",
            "crop:60x20:bottom-right",
            // A crop-rect the chain fuses with its resize: the
            // conversion follows the resize.
            "crop-rect:10x10:90x70/40x30",
        ] {
            let ours = pixels(&source, remainder);
            assert!(
                ours == converted_after(&img, &icc, remainder),
                "{name} {remainder}: not the resample converted"
            );
            // The two orders part: the test sees which one ran.
            let first = converted_first(&img, &icc, remainder);
            assert!(
                ours != image::load_from_memory(&first.bytes).unwrap(),
                "{name} {remainder}: the orders agree"
            );
        }
    }
}

#[test]
fn the_operations_after_the_first_resample_see_srgb() {
    // `40x0/filters:sharpen(1)`: the resample, the conversion,
    // then the filter, on the converted pixels.
    let img = picture(120, 80);
    let icc = display_p3();
    let ours = render(&tagged(&img, &icc), "40x0/filters:sharpen(1)");
    let resampled = converted_after(&img, &icc, "40x0");
    let theirs = render(&png(&resampled), "filters:sharpen(1)");
    assert_eq!(ours.bytes, theirs.bytes);
}

#[test]
fn a_reduced_jpeg_decode_converts_after_its_resample() {
    // A JPEG shrunk far enough decodes at reduced scale (issue
    // #653), and the resize finishes from the reduced frame:
    // the conversion follows that resize. The profile rides in
    // its own segment, so the tagged and untagged files decode
    // to the same frame.
    let rgb = picture(240, 160).to_rgb8();
    let mut compressor = turbojpeg::Compressor::new().unwrap();
    compressor.set_quality(90).unwrap();
    let plain = compressor
        .compress_to_vec(turbojpeg::Image {
            pixels: rgb.as_raw().as_slice(),
            width: 240,
            pitch: 240 * 3,
            height: 160,
            format: turbojpeg::PixelFormat::RGB,
        })
        .unwrap();
    let icc = display_p3();
    let phone = crate::color::inject_jpeg(
        &plain,
        Some(&icc),
        &crate::color::SourceMeta::default(),
        false,
    );
    let ops = ops_of("50x0/filters:format(png)");
    let directives = crate::url::RequestDirectives::analyze(&ops);
    let ctx = ProcessContext::default();
    let source = Engine::sniff_source(&phone).unwrap();
    let Ok(Decoded::Still(frame, _, Some(reduced), Some(0))) =
        Engine::decode_source(&source, &ops, &ctx, &directives, false)
    else {
        panic!("not a reduced frame left to the chain to convert");
    };
    assert_eq!(reduced.full, (240, 160));
    assert_eq!((frame.width(), frame.height()), (120, 80));
    let ours = pixels(&phone, "50x0/filters:format(png)");
    let untagged = pixels(&plain, "50x0/filters:format(png)");
    assert!(ours == crate::color::convert_to_srgb(untagged, &icc));
}

#[test]
fn every_other_request_converts_before_the_chain() {
    // Byte for byte the render of the converted frame: first
    // operations that resample nothing, or more pixels than the
    // frame holds, or that read the frame's pixels or paint
    // over them.
    let img = picture(120, 80);
    let icc = display_p3();
    let source = tagged(&img, &icc);
    for remainder in [
        "filters:format(png)",
        "120x80",
        "200x0",
        "fit-in:400x400",
        "crop:200x200",
        "pad:60x60",
        "crop:30x30:smart",
        "crop-rect:10x10:90x70",
        // A filter after the resize keeps the crop-rect apart
        // from it, so the first operation resamples nothing.
        "crop-rect:10x10:90x70/40x30/filters:sharpen(1)",
        "focal:10x10:50x50/crop:30x30",
    ] {
        assert_eq!(
            render(&source, remainder).bytes,
            converted_first(&img, &icc, remainder).bytes,
            "{remainder}"
        );
    }
}

#[test]
fn keep_profile_keeps_its_conversion_before_the_chain() {
    // `keep_profile` on an output that cannot carry the
    // profile converts, as before the chain: the same file as
    // the converted frame's.
    let img = picture(120, 80);
    let icc = display_p3();
    let kept = render(
        &tagged(&img, &icc),
        "40x0/filters:keep_profile:format(webp)",
    );
    let first = converted_first(&img, &icc, "40x0/filters:format(webp)");
    assert_eq!(kept.bytes, first.bytes);
}

#[test]
fn deep_alpha_and_gray_frames_convert_before_the_chain() {
    let img = picture(120, 80);
    let icc = display_p3();
    let rgba = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(120, 80, |x, y| {
        let [r, g, b] = img.to_rgb8().get_pixel(x, y).0;
        image::Rgba([r, g, b, (x * 2 + y) as u8])
    }));
    let rgb16 = DynamicImage::ImageRgb16(img.to_rgb16());
    for (name, frame) in [("rgba8", rgba), ("rgb16", rgb16)] {
        for remainder in ["40x0", "40x0/filters:format(jpeg)"] {
            assert_eq!(
                render(&tagged(&frame, &icc), remainder).bytes,
                converted_first(&frame, &icc, remainder).bytes,
                "{name} {remainder}"
            );
        }
    }
    // A gray frame is not converted, whatever its profile.
    let gray = DynamicImage::ImageLuma8(img.to_luma8());
    assert_eq!(
        render(&tagged(&gray, &icc), "40x0").bytes,
        render(&png(&gray), "40x0").bytes
    );
}

#[test]
fn a_source_tagged_srgb_renders_as_an_untagged_one_after_a_resample() {
    // Issue #662's sRGB profile as a phone or an editor writes
    // it: sRGB in effect, so nothing converts, before the chain
    // or after.
    let icc = crate::color::extract_source_meta(
        include_bytes!("../../tests/functional/corpus/person-fullbody.jpg"),
        false,
    )
    .icc
    .expect("the corpus photo embeds a profile");
    let img = picture(120, 80);
    for remainder in ["40x0", "fit-in:50x50", "crop:30x30"] {
        assert_eq!(
            render(&tagged(&img, &icc), remainder).bytes,
            render(&png(&img), remainder).bytes,
            "{remainder}"
        );
    }
}

#[test]
fn a_four_component_jpeg_converts_before_the_chain() {
    // A CMYK or YCCK JPEG decodes to RGB through the decoder's
    // own conversion. Even under an RGB profile, which such a
    // file should not carry, the profile converts that frame
    // before the chain, as before.
    let rgb = picture(120, 80).to_rgb8();
    let cmyk: Vec<u8> = rgb
        .pixels()
        .flat_map(|p| [p[0], p[1], p[2], 255 - p[0] / 2])
        .collect();
    let icc = display_p3();
    for colorspace in [turbojpeg::Colorspace::CMYK, turbojpeg::Colorspace::YCCK] {
        let mut compressor = turbojpeg::Compressor::new().unwrap();
        compressor.set_quality(90).unwrap();
        compressor.set_colorspace(colorspace).unwrap();
        let plain = compressor
            .compress_to_vec(turbojpeg::Image {
                pixels: cmyk.as_slice(),
                width: 120,
                pitch: 120 * 4,
                height: 80,
                format: turbojpeg::PixelFormat::CMYK,
            })
            .unwrap();
        assert!(!is_rgb_jpeg(&plain), "{colorspace:?}");
        let file = crate::color::inject_jpeg(
            &plain,
            Some(&icc),
            &crate::color::SourceMeta::default(),
            false,
        );
        let frame = pixels(&plain, "filters:format(png)");
        for remainder in ["40x0/filters:format(png)", "crop:30x30/filters:format(png)"] {
            assert_eq!(
                render(&file, remainder).bytes,
                converted_first(&frame, &icc, remainder).bytes,
                "{colorspace:?} {remainder}"
            );
        }
    }
}

#[test]
fn the_conversion_waits_where_the_rule_says() {
    // `chain::convert_after` on a 120x80 frame, at DPR 1
    // without `no_upscale` unless the case says otherwise.
    let after = |remainder: &str, dpr: f32, no_upscale: bool| {
        chain::convert_after(&ops_of(remainder), (120, 80), None, dpr, no_upscale)
    };
    for (remainder, want) in [
        ("40x0", Some(0)),
        ("40x0/filters:sharpen(1)", Some(0)),
        ("119x80", Some(0)),
        ("fit-in:50x50", Some(0)),
        ("crop:30x30", Some(0)),
        ("crop:30x30:left", Some(0)),
        ("crop-rect:10x10:90x70/40x30", Some(1)),
        // The count is of the result, not of the window it is
        // cut from: a crop that enlarges a small window to fewer
        // pixels than the frame holds converts after it too.
        ("crop:240x10", Some(0)),
        ("crop-rect:0x0:20x20/40x40", Some(1)),
        // No fewer pixels: the size the frame has, or more.
        ("120x80", None),
        ("120x0", None),
        ("200x0", None),
        ("fit-in:400x400", None),
        ("crop:200x200", None),
        ("crop-rect:0x0:120x80/200x0", None),
        // Not a resample by size alone, or not first.
        ("crop:30x30:smart", None),
        ("pad:60x60", None),
        ("crop-rect:10x10:90x70", None),
        ("crop-rect:10x10:90x70/40x30/filters:sharpen(1)", None),
        ("filters:sharpen(1)", None),
        ("focal:10x10:50x50/crop:30x30", None),
    ] {
        assert_eq!(after(remainder, 1.0, false), want, "{remainder}");
    }
    // The target the operation resolves: under DPR, and held to
    // the source's size under `no_upscale`.
    assert_eq!(after("40x0", 2.0, false), Some(0));
    assert_eq!(after("40x0", 4.0, false), None);
    assert_eq!(after("crop:30x30", 4.0, false), None);
    assert_eq!(after("200x0", 1.0, true), None);
    assert_eq!(after("crop:240x120", 1.0, false), None);
    assert_eq!(after("crop:240x120", 1.0, true), Some(0));
    // A reduced frame: the target resolves against the image it
    // stands for, and is held to the frame's pixels.
    let reduced = jpeg_scaled::Reduced {
        full: (480, 320),
        window: (0.0, 0.0, 120.0, 80.0),
    };
    let ops = ops_of("100x0");
    assert_eq!(
        chain::convert_after(&ops, (120, 80), Some(reduced), 1.0, false),
        Some(0)
    );
}
