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
    let Ok(Decoded::Still(frame, _, Some(reduced), None, Some(0))) =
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
        chain::convert_after(&ops_of(remainder), (120, 80), None, None, dpr, no_upscale)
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
        chain::convert_after(&ops, (120, 80), None, Some(reduced), 1.0, false),
        Some(0)
    );
}

/// A Display P3 matrix profile that also carries an A2B0 lookup
/// table, as calibration tools write them: moxcms converts it
/// through the table, with its two-buffer transform, where it
/// converts the plain matrix profiles in place.
fn p3_with_a_table() -> Vec<u8> {
    let mut profile = moxcms::ColorProfile::new_display_p3();
    let xyz = [
        [0.5151_f64, 0.2920, 0.1571],
        [0.2412, 0.6922, 0.0666],
        [0.0, 0.0419, 0.7841],
    ];
    let mut corners = Vec::new();
    for r in [0.0, 1.0] {
        for g in [0.0, 1.0] {
            for b in [0.0, 1.0] {
                for [from_r, from_g, from_b] in xyz {
                    let value: f64 = r * from_r + g * from_g + b * from_b;
                    corners.push((value * 32768.0).round() as u16);
                }
            }
        }
    }
    profile.lut_a_to_b_perceptual = Some(moxcms::LutWarehouse::Lut(moxcms::LutDataType {
        num_input_channels: 3,
        num_output_channels: 3,
        num_clut_grid_points: 2,
        matrix: moxcms::Matrix3d::IDENTITY,
        num_input_table_entries: 2,
        num_output_table_entries: 2,
        input_table: moxcms::LutStore::Store16(vec![0, 65535, 0, 65535, 0, 65535]),
        clut_table: moxcms::LutStore::Store16(corners),
        output_table: moxcms::LutStore::Store16(vec![0, 65535, 0, 65535, 0, 65535]),
        lut_type: moxcms::LutType::Lut16,
    }));
    profile.encode().unwrap()
}

#[test]
fn turning_and_converting_commute() {
    // A frame decoded at full size reaches the chain as it is
    // stored, with its EXIF orientation still to apply (issue
    // #805), so the conversion before the chain now runs on the
    // stored frame where it ran on the upright one. It maps each
    // pixel on its own, so the two orders give the same bytes:
    // checked here, not assumed, since the conversion runs over
    // the frame as one buffer and a turn moves the pixels to
    // other places in it. Every orientation, the three layouts
    // the conversion converts, noise that takes every sample
    // value, odd sizes, and profiles converted in place and
    // through a table.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut frames = Vec::new();
    for (w, h) in [(75, 53), (31, 17)] {
        let n = (w * h) as usize;
        let rgb: Vec<u8> = (0..n * 3).map(|_| next() as u8).collect();
        let rgba: Vec<u8> = (0..n * 4).map(|_| next() as u8).collect();
        let rgb16: Vec<u16> = (0..n * 3).map(|_| next() as u16).collect();
        frames.push(DynamicImage::ImageRgb8(
            image::RgbImage::from_raw(w, h, rgb).unwrap(),
        ));
        frames.push(DynamicImage::ImageRgba8(
            image::RgbaImage::from_raw(w, h, rgba).unwrap(),
        ));
        frames.push(DynamicImage::ImageRgb16(
            image::ImageBuffer::from_raw(w, h, rgb16).unwrap(),
        ));
    }
    for (name, icc) in [
        ("p3", display_p3()),
        ("adobe", adobe_rgb()),
        ("p3 with a table", p3_with_a_table()),
    ] {
        for frame in &frames {
            let case = format!(
                "{name}, {:?} {}x{}",
                frame.color(),
                frame.width(),
                frame.height()
            );
            let converted = crate::color::convert_to_srgb(frame.clone(), &icc);
            assert!(
                converted.as_bytes() != frame.as_bytes(),
                "{case}: nothing converted"
            );
            for orientation in 1..=8 {
                let turned_first = crate::color::convert_to_srgb(
                    apply_orientation(frame.clone(), orientation),
                    &icc,
                );
                let converted_first = apply_orientation(converted.clone(), orientation);
                assert_eq!(
                    (
                        turned_first.width(),
                        turned_first.height(),
                        turned_first.color()
                    ),
                    (
                        converted_first.width(),
                        converted_first.height(),
                        converted_first.color()
                    ),
                    "{case}, orientation {orientation}"
                );
                assert!(
                    turned_first.as_bytes() == converted_first.as_bytes(),
                    "{case}, orientation {orientation}: the orders differ"
                );
            }
        }
    }
}

#[test]
fn the_rule_sizes_the_frame_upright() {
    // The chain works out every size on the upright image (issue
    // #805), so the rule does too: a frame stored 80x120 at
    // orientations 5 to 8, or 120x80 at 1 to 4, is the 120x80
    // frame of `the_conversion_waits_where_the_rule_says`, and
    // the rule answers as it does for that frame.
    let cases = [
        "40x0",
        "0x30",
        "40x40",
        "119x80",
        "fit-in:50x50",
        "fit-in:50x30:adaptive",
        "crop:30x30",
        "crop:60x20:top",
        "crop:240x10",
        "crop-rect:10x10:90x70/40x30",
        "crop-rect:0x0:20x20/40x40",
        "0x90",
        "fit-in:130x90",
        "120x80",
        "80x120",
        "200x0",
        "crop:200x200",
        "crop:240x120",
        "pad:60x60",
        "crop:30x30:smart",
        "filters:sharpen(1)",
    ];
    for remainder in cases {
        let ops = ops_of(remainder);
        for (dpr, no_upscale) in [(1.0, false), (1.0, true), (2.0, false), (0.5, true)] {
            let want = chain::convert_after(&ops, (120, 80), None, None, dpr, no_upscale);
            for orientation in 1..=8 {
                let stored = upright((120, 80), orientation);
                assert_eq!(
                    chain::convert_after(&ops, stored, Some(orientation), None, dpr, no_upscale),
                    want,
                    "{remainder}, orientation {orientation}, dpr {dpr}, no_upscale {no_upscale}"
                );
            }
        }
    }
    // Where the stored axes would answer otherwise: on the
    // upright 120x80 these are enlargements, 135x90 and 130x87,
    // or held to the frame's own pixels under `no_upscale`; read
    // on the stored 80x120 as if it stood upright, they would be
    // shrinks, 60x90 and 60x90.
    for (remainder, no_upscale) in [("0x90", false), ("fit-in:130x90", false), ("0x90", true)] {
        let ops = ops_of(remainder);
        assert_eq!(
            chain::convert_after(&ops, (80, 120), None, None, 1.0, no_upscale),
            Some(0),
            "{remainder} on the stored axes"
        );
        for orientation in 5..=8 {
            assert_eq!(
                chain::convert_after(&ops, (80, 120), Some(orientation), None, 1.0, no_upscale),
                None,
                "{remainder}, orientation {orientation}"
            );
        }
    }
}

/// `img` as a PNG or a JPEG that carries `icc` and an EXIF
/// `orientation`, as a phone or an editor writes it.
fn oriented(img: &DynamicImage, icc: &[u8], orientation: u16, jpeg: bool) -> Vec<u8> {
    let meta = crate::color::SourceMeta {
        exif_tiff: Some(super::unturned_tests::orientation_tiff(orientation)),
        ..Default::default()
    };
    if jpeg {
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
            .encode_image(img)
            .unwrap();
        crate::color::inject_jpeg(&out, Some(icc), &meta, true)
    } else {
        crate::color::inject_png(&png(img), Some(icc), &meta, true)
    }
}

/// A render's bytes, output size and source size, with the
/// frame turned upright before the chain runs (`turn_first`, as
/// every render did before issue #805) or as the chain takes it.
fn answer(bytes: &[u8], remainder: &str, turn_first: bool) -> (Vec<u8>, (u32, u32), (u32, u32)) {
    TURN_FIRST.set(turn_first);
    let out = Engine.process(bytes, &ops_of(remainder));
    TURN_FIRST.set(false);
    let out = out.unwrap_or_else(|e| panic!("{remainder}: {e:?}"));
    (
        out.bytes,
        (out.width, out.height),
        (out.source_width, out.source_height),
    )
}

#[test]
fn an_oriented_source_converts_where_its_upright_image_would() {
    // A P3 source stored turned, with the EXIF orientation that
    // turns it upright, at every orientation. Its render is the
    // one the chain makes when it turns the frame upright before
    // its first operation, wherever the chain turns it and
    // wherever the conversion runs; and a PNG's, losslessly
    // stored, is byte for byte the render of the upright image
    // without an orientation, so its conversion waits exactly
    // where the upright image's does. JPEG sources cover the
    // full-size decode and, through `40x0` and `crop:30x30`, the
    // reduced one, which the decode turns.
    let upright_img = picture(120, 80);
    let icc = display_p3();
    // (remainder, whether the conversion waits for the first
    // resample of the upright 120x80).
    let cases = [
        ("40x0", true),
        ("0x30", true),
        ("40x40", true),
        ("fit-in:50x50", true),
        ("fit-in:50x30:adaptive", true),
        ("crop:30x30", true),
        ("crop:60x20:top", true),
        ("crop-rect:10x10:90x70/40x30", true),
        ("40x0/filters:sharpen(1)", true),
        // Enlargements of the upright image that the stored
        // 80x120 axes would have taken for shrinks.
        ("0x90", false),
        ("fit-in:130x90", false),
        ("200x0", false),
        ("pad:60x60", false),
        ("crop:30x30:smart", false),
        ("filters:format(png)", false),
    ];
    let mut unturned = 0;
    for orientation in 1..=8_u16 {
        let o = u32::from(orientation);
        // The stored frame the orientation turns upright: 6 and
        // 8 undo each other, and every other turn undoes itself.
        let undo = match o {
            6 => 8,
            8 => 6,
            o => o,
        };
        let stored = apply_orientation(upright_img.clone(), undo);
        assert!(apply_orientation(stored.clone(), o).as_bytes() == upright_img.as_bytes());
        for jpeg in [false, true] {
            let source = oriented(&stored, &icc, orientation, jpeg);
            for (remainder, waits) in cases {
                let case = format!("jpeg {jpeg}, orientation {orientation}, {remainder}");
                let turned = answer(&source, remainder, true);
                let before = UNTURNED_READS.get();
                let ours = answer(&source, remainder, false);
                unturned += usize::from(UNTURNED_READS.get() > before);
                assert_eq!((ours.1, ours.2), (turned.1, turned.2), "{case}");
                assert!(ours.0 == turned.0, "{case}: not the turned frame's render");
                if jpeg {
                    continue;
                }
                let plain = answer(&tagged(&upright_img, &icc), remainder, false);
                assert_eq!((ours.1, ours.2), (plain.1, plain.2), "{case}");
                assert!(ours.0 == plain.0, "{case}: not the upright image's render");
                let first = converted_first(&upright_img, &icc, remainder);
                assert_eq!(ours.0 == first.bytes, !waits, "{case}: the wrong order");
            }
        }
    }
    // The stored frame was read by the first resample, with the
    // conversion after it, on most of the orientations and cases
    // that turn it.
    assert!(unturned > 50, "{unturned} renders read the frame unturned");
}
