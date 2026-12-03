//! The byte budget an output step is held to (issue #784). A
//! step allocates its output in the layout of the frame in
//! hand, so a 16-bit or float frame takes two to four times
//! the bytes of an 8-bit one at the same size. A step whose
//! frame would pass the bytes an RGBA8 frame at the pixel
//! limit holds is refused before it allocates; one at the
//! budget renders as it did.

use super::*;

/// A `width` x `height` frame in `layout`, one color.
fn frame(layout: image::ColorType, width: u32, height: u32) -> DynamicImage {
    let rgba = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        width,
        height,
        image::Rgba([40, 120, 200, 255]),
    ));
    match layout {
        image::ColorType::Rgba8 => rgba,
        image::ColorType::Rgb8 => DynamicImage::ImageRgb8(rgba.to_rgb8()),
        image::ColorType::L8 => DynamicImage::ImageLuma8(rgba.to_luma8()),
        image::ColorType::La16 => DynamicImage::ImageLumaA16(rgba.to_luma_alpha16()),
        image::ColorType::Rgba16 => DynamicImage::ImageRgba16(rgba.to_rgba16()),
        image::ColorType::Rgb16 => DynamicImage::ImageRgb16(rgba.to_rgb16()),
        image::ColorType::Rgba32F => DynamicImage::ImageRgba32F(rgba.to_rgba32f()),
        image::ColorType::Rgb32F => DynamicImage::ImageRgb32F(rgba.to_rgb32f()),
        other => panic!("no frame for {other:?}"),
    }
}

/// The chain's image for `remainder` (operations only) over
/// `img`, or its refusal.
fn chain(img: DynamicImage, remainder: &str) -> Result<DynamicImage, EngineError> {
    let (ops, _) = crate::url::parse_operations(&format!("{remainder}/example.com/a.png")).unwrap();
    let directives = crate::url::RequestDirectives::analyze(&ops);
    let ctx = ProcessContext::default();
    apply_operations(img, &ops, None, 1.0, &ctx, &directives, None).map(|outcome| outcome.img)
}

/// The refusal `remainder` gets over `img`. A match, not
/// `unwrap_err`: on a regression the image is hundreds of
/// megabytes, and its `Debug` form would flood the log.
fn refusal(img: DynamicImage, remainder: &str) -> String {
    let layout = img.color();
    match chain(img, remainder) {
        Err(err) => {
            assert!(
                matches!(err, EngineError::Unsupported(_)),
                "{layout:?} {remainder}: {err:?}"
            );
            err.to_string()
        }
        Ok(out) => panic!(
            "{layout:?} {remainder} rendered {}x{} as {:?}",
            out.width(),
            out.height(),
            out.color()
        ),
    }
}

/// The refusal of a `width` x `height` frame at `bytes` a
/// pixel.
fn past_budget(width: u32, height: u32, bytes: u32) -> String {
    let unit = if bytes == 1 { "byte" } else { "bytes" };
    format!(
        "unsupported operation: requested output {width}x{height} at {bytes} {unit} a pixel \
         exceeds the 400000000 byte limit"
    )
}

#[test]
fn a_float_and_a_sixteen_bit_resize_at_the_byte_limit_render_and_past_it_are_refused() {
    // 5000x5000 at 16 bytes a pixel and 10000x5000 at 8 hold
    // exactly the bytes of an RGBA8 frame at the 100 million
    // pixel limit: both render, in their own layout. One more
    // row passes the budget, inside the pixel limit.
    for (layout, at, bytes) in [
        (image::ColorType::Rgba32F, (5000, 5000), 16),
        (image::ColorType::Rgba16, (10000, 5000), 8),
    ] {
        let (w, h) = at;
        assert_eq!(
            refusal(frame(layout, 2, 2), &format!("{w}x{}", h + 1)),
            past_budget(w, h + 1, bytes),
            "{layout:?}"
        );
        let out = chain(frame(layout, 2, 2), &format!("{w}x{h}"))
            .unwrap_or_else(|err| panic!("{layout:?} {w}x{h}: {err}"));
        assert_eq!(
            (out.width(), out.height(), out.color()),
            (w, h, layout),
            "{layout:?}"
        );
    }
}

#[test]
fn every_step_that_grows_a_deep_frame_is_held_to_the_byte_limit() {
    // Each refusal names the frame the step would allocate
    // in the frame's layout, before it allocates it: the
    // resize closing a crop, a fit-in, the image a pad fits
    // into its canvas, and the cover a blurred pad scales the
    // image to before it crops and blurs it.
    let float = image::ColorType::Rgba32F;
    for (remainder, refused) in [
        ("5000x5001", past_budget(5000, 5001, 16)),
        ("fit-in:5001x5001", past_budget(5001, 5001, 16)),
        ("crop:5000x5001", past_budget(5000, 5001, 16)),
        ("pad:5001x5001", past_budget(5001, 5001, 16)),
    ] {
        assert_eq!(
            refusal(frame(float, 2, 2), remainder),
            refused,
            "{remainder}"
        );
    }
    // A 2:1 frame padded into a square: the image fits at
    // 4000x2000 and the canvas is 4000x4000, both inside the
    // budget, but the blurred backdrop first scales the frame
    // to cover the canvas, 8000x4000 in its own layout.
    assert_eq!(
        refusal(frame(float, 2, 1), "pad:4000x4000:blur"),
        past_budget(8000, 4000, 16)
    );
    // The same pad with a solid fill renders: its canvas is
    // RGBA8.
    let out = chain(frame(float, 2, 1), "pad:4000x4000").unwrap();
    assert_eq!(
        (out.width(), out.height(), out.color()),
        (4000, 4000, image::ColorType::Rgba8)
    );
}

#[test]
fn a_hinted_factor_steps_down_from_a_frame_past_the_byte_limit() {
    // A DPR client hint is advisory (issue #529): when it
    // alone takes a step past the byte budget, the render
    // steps the factor down as it does at the pixel limit.
    // 2000x2000 at factor 3 is 6000x6000, inside the pixel
    // limit but 576 MB as float; at factor 2 it is 256 MB.
    let mut tiff = Vec::new();
    frame(image::ColorType::Rgba32F, 2, 2)
        .write_to(&mut Cursor::new(&mut tiff), image::ImageFormat::Tiff)
        .unwrap();
    let (ops, _) =
        crate::url::parse_operations("2000x2000/filters:format(jpeg)/example.com/a.tif").unwrap();
    let out = Engine
        .process_preferred(
            &tiff,
            &ops,
            ProcessContext {
                dpr: Some(3.0),
                ..Default::default()
            },
        )
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!((out.width, out.height), (4000, 4000));
}

#[test]
fn the_byte_limit_binds_only_past_four_bytes_a_pixel() {
    use super::limits::{MAX_OUTPUT_BYTES, check_output_bytes};
    use image::ColorType;
    assert_eq!(MAX_OUTPUT_BYTES, 4 * MAX_OUTPUT_PIXELS);
    // Every 8-bit layout, and 16-bit gray with or without
    // alpha, fits at the pixel limit: the pixel limit is what
    // holds them.
    for layout in [
        ColorType::L8,
        ColorType::La8,
        ColorType::Rgb8,
        ColorType::Rgba8,
        ColorType::L16,
        ColorType::La16,
    ] {
        assert!(
            check_output_bytes(10_000, 10_000, layout).is_ok(),
            "{layout:?}"
        );
    }
    // The wider layouts reach the byte limit first: they fit
    // at it, and one more row passes it.
    for (layout, (w, h)) in [
        (ColorType::Rgb16, (10_000, 6_666)),
        (ColorType::Rgba16, (10_000, 5_000)),
        (ColorType::Rgb32F, (10_000, 3_333)),
        (ColorType::Rgba32F, (5_000, 5_000)),
    ] {
        assert!(check_output_bytes(w, h, layout).is_ok(), "{layout:?}");
        let err = check_output_bytes(w, h + 1, layout).unwrap_err();
        assert_eq!(
            err.to_string(),
            past_budget(w, h + 1, u32::from(layout.bytes_per_pixel())),
            "{layout:?}"
        );
    }
    let err = check_output_bytes(u32::MAX, u32::MAX, ColorType::Rgba32F).unwrap_err();
    assert!(err.to_string().ends_with("byte limit"), "{err}");
    // It reads as a refusal of an output size, so a hinted
    // DPR factor steps down from it (issue #529).
    let (ops, _) = crate::url::parse_operations("2000x2000/example.com/a.tif").unwrap();
    let directives = crate::url::RequestDirectives::analyze(&ops);
    let err = check_output_bytes(6_000, 6_000, ColorType::Rgba32F).unwrap_err();
    assert_eq!(
        hint_step_down(&err, &ops, &directives, Some(3.0)),
        Some(2.0)
    );
}

#[test]
fn a_scaled_overlay_part_past_the_byte_limit_is_refused() {
    // `overlay(...,width)` scales the part that lands in the
    // overlay's own layout before it becomes RGBA8: a 1x1 float
    // overlay at the full width of a 5001x5001 base would scale
    // a 5001x5001 part at 16 bytes a pixel. It is refused before
    // the part is scaled, as a step's image is.
    let base = DynamicImage::ImageLuma8(image::GrayImage::new(5001, 5001));
    let overlay = crate::filters::WatermarkImage::new(DynamicImage::ImageRgba32F(
        image::Rgba32FImage::from_pixel(1, 1, image::Rgba([0.8, 0.2, 0.2, 1.0])),
    ));
    let ctx = ProcessContext::default();
    let err = match blend_overlay(
        &ctx,
        &base,
        &overlay,
        0,
        0,
        100,
        crate::url::BlendMode::Normal,
        Some(100),
    ) {
        Err(err) => err,
        Ok(out) => panic!("composited {}x{}", out.width(), out.height()),
    };
    assert_eq!(err.to_string(), past_budget(5001, 5001, 16));
}

/// A 5x`height` strip in `layout`.
fn strip(layout: image::ColorType, height: u32) -> DynamicImage {
    frame(layout, 5, height)
}

#[test]
fn a_blurred_pad_of_an_eight_bit_color_image_renders_whatever_its_cover() {
    // A blurred pad scales the image to cover its canvas and
    // keeps the canvas's part of the cover. The cover follows
    // the ratio of the canvas's aspect to the image's, not the
    // output's size: over a 5x1000 strip, a 1000x1000 canvas
    // needs a 1000x200000 cover, 800 MB as RGBA8. An RGB8 or
    // RGBA8 image has only the canvas's part of it computed
    // (issue #806), so it renders, as it always did.
    for layout in [image::ColorType::Rgb8, image::ColorType::Rgba8] {
        let out = chain(strip(layout, 1000), "pad:1000x1000:blur")
            .unwrap_or_else(|err| panic!("{layout:?}: {err}"));
        assert_eq!(
            (out.width(), out.height(), out.color()),
            (1000, 1000, image::ColorType::Rgba8),
            "{layout:?}"
        );
    }
}

#[test]
fn a_blurred_pad_whose_whole_cover_passes_the_byte_limit_is_refused() {
    // An image in any other layout is scaled to the whole
    // cover, in its own layout, before the canvas is cut out of
    // it. That cover is held to the budget before the pad
    // allocates anything: at 8 bytes a pixel for RGBA16, 16 for
    // RGBA float and 4 for 16-bit gray with alpha, and at 1 for
    // 8-bit gray once the strip is a little more than twice as
    // long.
    for (layout, height, cover, bytes) in [
        (image::ColorType::Rgba16, 1000, (1000, 200_000), 8),
        (image::ColorType::Rgba32F, 1000, (1000, 200_000), 16),
        (image::ColorType::La16, 1000, (1000, 200_000), 4),
        (image::ColorType::L8, 2001, (1000, 400_200), 1),
    ] {
        assert_eq!(
            refusal(strip(layout, height), "pad:1000x1000:blur"),
            past_budget(cover.0, cover.1, bytes),
            "{layout:?}"
        );
    }
}

#[test]
fn a_blurred_pad_whose_whole_cover_fits_renders() {
    // The strip on a 100x100 canvas: a 100x20000 cover, within
    // the budget in every layout, renders as it always did,
    // whether the cover is built whole (8-bit gray, RGBA16) or
    // only the canvas's part of it (RGBA8).
    for layout in [
        image::ColorType::L8,
        image::ColorType::Rgba16,
        image::ColorType::Rgba8,
    ] {
        let out = chain(strip(layout, 1000), "pad:100x100:blur")
            .unwrap_or_else(|err| panic!("{layout:?}: {err}"));
        assert_eq!(
            (out.width(), out.height(), out.color()),
            (100, 100, image::ColorType::Rgba8),
            "{layout:?}"
        );
    }
}

#[test]
fn a_blurred_pad_whose_resample_frame_passes_the_byte_limit_is_refused() {
    // Issue #834: the crate scales a gray, 16-bit or float
    // image to its cover in two passes, the height first, at
    // the image's own width and at 16 bytes a pixel whatever
    // its layout. On a 10000x100 canvas a 1000x2501 8-bit gray
    // image needs a 10000x25010 cover, 250 MB, inside the
    // budget, but the frame between the passes is 1000x25010
    // at 16 bytes a pixel, 400.16 MB. It is refused before the
    // pad allocates anything, and so is a 1000x3600 16-bit gray
    // image on a 7000x100 canvas: a 7000x25200 cover of 353 MB,
    // and a 1000x25200 frame of 403 MB.
    for (layout, height, canvas, frame_h) in [
        (image::ColorType::L8, 2501, "10000x100", 25_010),
        (image::ColorType::L16, 3600, "7000x100", 25_200),
    ] {
        let img = DynamicImage::ImageLuma16(image::ImageBuffer::new(1000, height));
        let img = match layout {
            image::ColorType::L8 => DynamicImage::ImageLuma8(img.to_luma8()),
            _ => img,
        };
        assert_eq!(
            refusal(img, &format!("pad:{canvas}:blur")),
            past_budget(1000, frame_h, 16),
            "{layout:?}"
        );
    }
    // The bound is the budget itself: a 1000x2500 image on the
    // 10000x100 canvas builds a 1000x25000 frame, exactly
    // 400 MB, and is let through; one row more is not. The
    // whole covers of both fit.
    use super::resize::check_blurred_cover;
    let gray = image::ColorType::L8;
    assert!(check_blurred_cover((1000, 2500), (10000, 100), gray).is_ok());
    assert_eq!(
        check_blurred_cover((1000, 2501), (10000, 100), gray)
            .unwrap_err()
            .to_string(),
        past_budget(1000, 25_010, 16)
    );
    // A cover of the image's own size is a copy: the crate
    // builds no frame between passes, so none is held to the
    // budget. 16384x16000 at 16 bytes a pixel would be 4.2 GB.
    assert!(check_blurred_cover((16384, 16000), (100, 16000), gray).is_ok());
    // The whole cover is checked first, and named when it is
    // the frame past the budget.
    assert_eq!(
        check_blurred_cover((5, 2001), (1000, 1000), gray)
            .unwrap_err()
            .to_string(),
        past_budget(1000, 400_200, 1)
    );
}

/// A `width` x `height` image in `layout` whose channels vary
/// across it, so a resample and a blur of it move every value.
/// Its samples come from plain float arithmetic, which rounds
/// alike on every target. The gray layouts take their gray from
/// the blue channel, (u + v) / 2, rather than from the image
/// crate's luma conversion: that conversion fuses its
/// multiply-adds where the target has a fused multiply-add
/// (aarch64, and x86 built with FMA), so a gray sample could
/// round one way on the CI's Linux runners and another on its
/// macOS ones.
fn gradient(layout: image::ColorType, width: u32, height: u32) -> DynamicImage {
    let at = |x: u32, y: u32| {
        let (u, v) = (x as f32 / width as f32, y as f32 / height as f32);
        [u, v, (u + v) / 2.0, 1.0 - u * v / 2.0]
    };
    let to8 = |s: f32| (s * 255.0).round() as u8;
    let to16 = |s: f32| (s * 65535.0).round() as u16;
    let rgba = DynamicImage::ImageRgba32F(image::Rgba32FImage::from_fn(width, height, |x, y| {
        image::Rgba(at(x, y))
    }));
    match layout {
        image::ColorType::L8 => {
            DynamicImage::ImageLuma8(image::GrayImage::from_fn(width, height, |x, y| {
                image::Luma([to8(at(x, y)[2])])
            }))
        }
        image::ColorType::La8 => {
            DynamicImage::ImageLumaA8(image::GrayAlphaImage::from_fn(width, height, |x, y| {
                let [_, _, gray, alpha] = at(x, y);
                image::LumaA([to8(gray), to8(alpha)])
            }))
        }
        image::ColorType::L16 => {
            DynamicImage::ImageLuma16(image::ImageBuffer::from_fn(width, height, |x, y| {
                image::Luma([to16(at(x, y)[2])])
            }))
        }
        image::ColorType::La16 => {
            DynamicImage::ImageLumaA16(image::ImageBuffer::from_fn(width, height, |x, y| {
                let [_, _, gray, alpha] = at(x, y);
                image::LumaA([to16(gray), to16(alpha)])
            }))
        }
        image::ColorType::Rgb16 => DynamicImage::ImageRgb16(rgba.to_rgb16()),
        image::ColorType::Rgba16 => DynamicImage::ImageRgba16(rgba.to_rgba16()),
        image::ColorType::Rgb32F => DynamicImage::ImageRgb32F(rgba.to_rgb32f()),
        image::ColorType::Rgba32F => rgba,
        other => panic!("no gradient for {other:?}"),
    }
}

#[test]
fn a_blurred_pad_of_a_gray_or_deep_image_within_the_limit_renders_as_it_did() {
    // The check of issue #834 refuses before anything is
    // allocated and changes no pixel: blurred pads of gray,
    // 16-bit and float images within the budget render the
    // bytes they rendered before it, pinned here as SHA-256 of
    // the RGBA8 canvas, a wide and a tall canvas for each. The
    // check only reads sizes, so main renders these same bytes.
    // The images are built alike on every target (see
    // [`gradient`]). The 16-bit images with alpha get a canvas
    // they fit without a resample: fast_image_resize divides
    // out 16-bit alpha with one f32 division on x86, and with
    // an f32 reciprocal and a multiply on aarch64, which can
    // round a sample one step apart, so the fit's bytes would
    // differ between the CI's Linux and macOS runners. Their
    // blurred cover, whose frame the check holds, still
    // resamples.
    use sha2::Digest;
    let cases = [
        (
            image::ColorType::L8,
            "pad:200x100:blur",
            "c8b8955c0ed079a26f784de747ce0f19d1e4e01f7598256bf66f75106bec27fa",
        ),
        (
            image::ColorType::L8,
            "pad:60x120:blur",
            "0a1a933974a95f29200f51fed023a50c14de056e33e43e0c59a9534b0771e8c5",
        ),
        (
            image::ColorType::La8,
            "pad:200x100:blur",
            "3883a825d49c65bd8c93a8a329a22b3084056be420eb3b4a45bf4ec95292663f",
        ),
        (
            image::ColorType::L16,
            "pad:200x100:blur",
            "ae954894c591c0e1bc5385697a4bf54a2f5c9cb1a0bb240a88811cb122c2def5",
        ),
        (
            image::ColorType::L16,
            "pad:60x120:blur",
            "42c9a926e0d2c11443ea7230eba7389a3668ac0f80c58a9bccf416c7f7e34ce5",
        ),
        (
            image::ColorType::La16,
            "pad:200x48:blur",
            "e282615e376e9527e71251a360f9a7b0f1bc5c65186678dd515e57e3a480233b",
        ),
        (
            image::ColorType::Rgb16,
            "pad:200x100:blur",
            "1f93e6dc94e667d8c05f6486406671aab0b289d885d71bbb44a055a68fb0c5a5",
        ),
        (
            image::ColorType::Rgba16,
            "pad:64x120:blur",
            "b16c0385697d17a2db559f325b9d2059febab2647c6de741ce0da2f67bd90e38",
        ),
        (
            image::ColorType::Rgb32F,
            "pad:200x100:blur",
            "fb148037d3681536f065d0b45f60bafb406539de9a7c8cd4b00681a55d929b8c",
        ),
        (
            image::ColorType::Rgba32F,
            "pad:60x120:blur",
            "4a84c8e2161bf38dccb8fbf6bcc9388773061f2e2b88bb27cf650f0302b1abf4",
        ),
    ];
    let mut wrong = Vec::new();
    for (layout, pad, want) in cases {
        let out = chain(gradient(layout, 64, 48), pad)
            .unwrap_or_else(|err| panic!("{layout:?} {pad}: {err}"));
        assert_eq!(out.color(), image::ColorType::Rgba8, "{layout:?} {pad}");
        let got = hex::encode(sha2::Sha256::digest(out.as_bytes()));
        if got != want {
            wrong.push(format!("{layout:?} {pad}: {got}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
