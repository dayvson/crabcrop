//! Animated GIF frames composited by rows (issue #789).
//!
//! The image crate's GIF frame iterator (image 0.25.10,
//! `codecs/gif.rs`, `GifFrameIterator`) puts every frame on the
//! logical screen one pixel at a time, each through
//! `get_pixel_mut(x, y)`. This is a port of that iterator: the
//! gif crate decodes each frame as the image crate has it decode
//! (RGBA output, nothing else set), and the same canvas rules run
//! over the rows of the frame and of the screen:
//!
//! - a pixel the frame leaves transparent (alpha 0) shows the
//!   pixel the previous frames left, and every other pixel is the
//!   frame's;
//! - the screen outside the frame shows what the previous frames
//!   left;
//! - after the frame, its rectangle is kept (`Keep`, and `Any`,
//!   which viewers treat the same), cleared to transparent black
//!   (`Background`; the screen's background colour is not used,
//!   as the image crate does not use it) or left as it was before
//!   the frame (`Previous`).
//!
//! So every frame comes out byte for byte what the iterator hands
//! back, and every failure is the iterator's, in its words: the
//! same limits charged in the same order, the same decoder errors.
//! A test pins the two together (`gif_anim/tests.rs`). A
//! 12-frame 800x533 photo GIF decodes in 65 ms where the
//! iterator took 71 ms, and the corpus' 480x320 animation in
//! 21.7 ms where it took 24.5 ms.

use std::io::Read;

use image::error::{DecodingError, ImageFormatHint, UnsupportedError, UnsupportedErrorKind};
use image::{ColorType, ImageError, ImageFormat, ImageResult, Limits};

/// The frames of a GIF, composited onto its logical screen: the
/// image crate's frame iterator, by rows.
pub(super) struct GifFrames<R: Read> {
    reader: gif::Decoder<R>,
    width: u32,
    height: u32,
    /// What the frames so far leave on the screen for the next
    /// one: RGBA, `width` by `height`, made with the first frame.
    previous: Option<Vec<u8>>,
    limits: Limits,
    /// Set at the end of the file, after which no frame comes.
    is_end: bool,
}

/// A gif crate error as the image crate words it.
fn from_decoding(err: gif::DecodingError) -> ImageError {
    match err {
        gif::DecodingError::Io(io_err) => ImageError::IoError(io_err),
        other => ImageError::Decoding(DecodingError::new(ImageFormat::Gif.into(), other)),
    }
}

impl<R: Read> GifFrames<R> {
    /// Read the GIF's header from `r` and hold its frames to
    /// `limits`, as the image crate's `GifDecoder::new` and
    /// `set_limits` do.
    pub(super) fn new(r: R, limits: Limits) -> ImageResult<Self> {
        let mut options = gif::DecodeOptions::new();
        options.set_color_output(gif::ColorOutput::RGBA);
        let reader = options.read_info(r).map_err(from_decoding)?;
        let (width, height) = (u32::from(reader.width()), u32::from(reader.height()));
        limits.check_support(&image::LimitSupport::default())?;
        limits.check_dimensions(width, height)?;
        Ok(GifFrames {
            reader,
            width,
            height,
            previous: None,
            limits,
            is_end: false,
        })
    }
}

/// Put `frame`'s pixels over `canvas`, a run of pixels of the
/// same length that holds what the previous frames left there,
/// and then dispose of the run in `previous` as `dispose` says.
/// A frame pixel whose alpha is 0 leaves the canvas pixel as it
/// was. Both runs are whole RGBA pixels, `4 * n` bytes, so no
/// byte is left over the pixels.
fn composite_run(
    dispose: gif::DisposalMethod,
    frame: &[u8],
    canvas: &mut [u8],
    previous: &mut [u8],
) {
    let (from, rest) = frame.as_chunks::<4>();
    debug_assert!(rest.is_empty() && frame.len() == canvas.len());
    for (from, to) in from.iter().zip(canvas.as_chunks_mut::<4>().0) {
        if from[3] != 0 {
            *to = *from;
        }
    }
    dispose_run(dispose, canvas, previous);
}

/// What the frame leaves for the next one in its rectangle: the
/// run as composited (`Keep`, `Any`), transparent black
/// (`Background`), or what was there before it (`Previous`).
fn dispose_run(dispose: gif::DisposalMethod, composited: &[u8], previous: &mut [u8]) {
    match dispose {
        gif::DisposalMethod::Any | gif::DisposalMethod::Keep => {
            previous.copy_from_slice(composited);
        }
        gif::DisposalMethod::Background => previous.fill(0),
        gif::DisposalMethod::Previous => {}
    }
}

impl<R: Read> Iterator for GifFrames<R> {
    type Item = ImageResult<image::Frame>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.is_end {
            return None;
        }
        let (width, height) = (self.width, self.height);
        // The screen the frames are left on, charged to the limits
        // for the life of the iterator, made before the first frame.
        if self.previous.is_none() {
            if let Err(e) = self.limits.reserve_buffer(width, height, ColorType::Rgba8) {
                return Some(Err(e));
            }
            self.previous = Some(vec![0; width as usize * height as usize * 4]);
        }
        let (left, top, frame_width, frame_height, dispose, delay) =
            match self.reader.next_frame_info() {
                Ok(Some(frame)) => (
                    u32::from(frame.left),
                    u32::from(frame.top),
                    u32::from(frame.width),
                    u32::from(frame.height),
                    frame.dispose,
                    // In hundredths of a second.
                    image::Delay::from_numer_denom_ms(u32::from(frame.delay) * 10, 1),
                ),
                Ok(None) => return None,
                Err(err) => {
                    if let gif::DecodingError::Io(e) = &err
                        && e.kind() == std::io::ErrorKind::UnexpectedEof
                    {
                        self.is_end = true;
                    }
                    return Some(Err(from_decoding(err)));
                }
            };
        // This frame's own buffers are charged to a copy of the
        // limits, freed with them at the end of the call.
        let mut local_limits = self.limits.clone();
        if let Err(e) = local_limits.reserve_buffer(frame_width, frame_height, ColorType::Rgba8) {
            return Some(Err(e));
        }
        let mut pixels = vec![0; self.reader.buffer_size()];
        if let Err(err) = self.reader.read_into_buffer(&mut pixels) {
            return Some(Err(from_decoding(err)));
        }
        let Some(mut decoded) = image::RgbaImage::from_raw(frame_width, frame_height, pixels)
        else {
            return Some(Err(ImageError::Unsupported(
                UnsupportedError::from_format_and_kind(
                    ImageFormatHint::Exact(ImageFormat::Gif),
                    UnsupportedErrorKind::GenericFeature(format!(
                        "Image dimensions ({frame_width}, {frame_height}) are too large"
                    )),
                ),
            )));
        };
        let previous = self.previous.as_mut().expect("made above");
        let screen = if (left, top) == (0, 0) && (width, height) == (frame_width, frame_height) {
            // The frame covers the screen: it becomes the screen,
            // with what the previous frames left where it is
            // transparent. Both are the screen's RGBA pixels, so no
            // byte is left over the pixels.
            let pixels: &mut [u8] = &mut decoded;
            let (from, rest) = previous.as_chunks::<4>();
            debug_assert!(rest.is_empty() && previous.len() == pixels.len());
            for (from, to) in from.iter().zip(pixels.as_chunks_mut::<4>().0) {
                if to[3] == 0 {
                    *to = *from;
                }
            }
            dispose_run(dispose, pixels, previous);
            decoded
        } else {
            if let Err(e) = local_limits.reserve_buffer(width, height, ColorType::Rgba8) {
                return Some(Err(e));
            }
            // What the previous frames left, with the part of the
            // frame on the screen put over it, row by row.
            let mut canvas = previous.clone();
            let columns = left.min(width)..left.saturating_add(frame_width).min(width);
            let rows = top.min(height)..top.saturating_add(frame_height).min(height);
            let run = columns.len() * 4;
            if run > 0 {
                for y in rows {
                    let on_screen = (y as usize * width as usize + columns.start as usize) * 4;
                    let in_frame = ((y - top) as usize * frame_width as usize) * 4;
                    composite_run(
                        dispose,
                        &decoded.as_raw()[in_frame..in_frame + run],
                        &mut canvas[on_screen..on_screen + run],
                        &mut previous[on_screen..on_screen + run],
                    );
                }
            }
            image::RgbaImage::from_raw(width, height, canvas).expect("the screen's size")
        };
        Some(Ok(image::Frame::from_parts(screen, 0, 0, delay)))
    }
}

#[cfg(test)]
mod tests;
