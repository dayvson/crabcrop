//! The TIFF stream of a source's EXIF, found where kamadak-exif's
//! container reader (`exif::Reader::read_from_container`) finds it
//! (issue #865). That reader parses the stream as soon as it has
//! found it, keeping every entry of every IFD it walks, so the
//! decode finds the stream here and reads the orientation from it
//! without kamadak-exif ([`crate::color::tiff_orientation`]). Each
//! walk here is kamadak-exif 0.6's own, on the source's bytes: it
//! takes the same stream, or none where that reader takes none or
//! fails, and does work in proportion to the bytes it walks. A
//! JPEG's walk is [`super::jpeg_exif`], which stops at the first
//! scan (issue #788).

use std::borrow::Cow;

/// How much of a source kamadak-exif reads to tell its container.
const SNIFF_BYTES: usize = 4096;

/// The PNG signature.
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// The compatible brands kamadak-exif takes an ISOBMFF file's
/// `ftyp` to name an HEIF by.
const HEIF_BRANDS: [&[u8; 4]; 2] = [b"mif1", b"msf1"];

/// The most bytes of an HEIF's Exif item kamadak-exif reads.
const MAX_HEIF_EXIF_BYTES: usize = 131_070;

/// The TIFF stream of `bytes`' EXIF, as kamadak-exif's container
/// reader finds it: the whole file for a TIFF; the first EXIF APP1
/// segment ahead of the first scan for a JPEG; the first `eXIf`
/// chunk for a PNG; the Exif item, past its header offset, for an
/// HEIF (an HEIC or an AVIF); and the first `EXIF` chunk for a
/// WebP. `None` for any other source, or where that reader finds
/// no stream or fails.
pub(super) fn exif_stream(bytes: &[u8]) -> Option<Cow<'_, [u8]>> {
    let head = &bytes[..bytes.len().min(SNIFF_BYTES)];
    if head.starts_with(b"II*\0") || head.starts_with(b"MM\0*") {
        Some(Cow::Borrowed(bytes))
    } else if head.starts_with(&[0xFF, 0xD8]) {
        super::jpeg_exif(bytes).map(Cow::Borrowed)
    } else if head.starts_with(PNG_SIGNATURE) {
        png_exif(bytes).map(Cow::Borrowed)
    } else if is_heif(head) {
        heif_exif(bytes).map(Cow::Owned)
    } else if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP" {
        webp_exif(bytes).map(Cow::Borrowed)
    } else {
        None
    }
}

/// The first `eXIf` chunk of a PNG, wherever it is: the walk goes
/// on past the image data, and fails at a chunk that runs past the
/// end.
fn png_exif(bytes: &[u8]) -> Option<&[u8]> {
    let mut at = PNG_SIGNATURE.len();
    while at < bytes.len() {
        let len = be_u32(bytes, at)? as usize;
        let kind = bytes.get(at + 4..at + 8)?;
        at += 8;
        if kind == b"eXIf" {
            return bytes.get(at..at.checked_add(len)?);
        }
        // The chunk's data and its CRC.
        at = at.checked_add(len)?.checked_add(4)?;
    }
    None
}

/// The first `EXIF` chunk of a WebP, among the chunks the RIFF
/// header's size spans: the walk fails at a chunk that runs past
/// that size or past the end.
fn webp_exif(bytes: &[u8]) -> Option<&[u8]> {
    let mut left = (le_u32(bytes, 4)? as usize).checked_sub(4)?;
    let mut at = 12;
    while left > 0 {
        left = left.checked_sub(8)?;
        let kind = bytes.get(at..at + 4)?;
        let mut size = le_u32(bytes, at + 4)? as usize;
        at += 8;
        left = left.checked_sub(size)?;
        if kind == b"EXIF" {
            return bytes.get(at..at.checked_add(size)?);
        }
        // A chunk of an odd size is padded to an even one,
        // unless it is the last.
        if !size.is_multiple_of(2) && left > 0 {
            left -= 1;
            size += 1;
        }
        at = at.checked_add(size)?;
        if at > bytes.len() {
            return None;
        }
    }
    None
}

/// Whether `head`, the first [`SNIFF_BYTES`] of a source, is an
/// HEIF: its first `ftyp` box, among the whole boxes `head` holds,
/// names one of [`HEIF_BRANDS`] among its compatible brands.
fn is_heif(head: &[u8]) -> bool {
    let mut boxes = Boxes(head);
    while let Some((kind, mut body)) = boxes.child() {
        if kind == b"ftyp" {
            return body.take(8).is_some() && body.has_heif_brand();
        }
    }
    false
}

/// The Exif item of an HEIF, past the offset its first four bytes
/// state, read from the file's first `meta` box once an `ftyp` box
/// that names an HEIF brand has come before it.
fn heif_exif(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut block = heif_exif_block(bytes)?;
    let offset = be_u32(&block, 0)? as usize;
    if block.len() - 4 < offset {
        return None;
    }
    block.drain(..4 + offset);
    Some(block)
}

/// The Exif item of an HEIF, its header offset included.
fn heif_exif_block(bytes: &[u8]) -> Option<Vec<u8>> {
    let end = bytes.len() as u64;
    // The reader's position, which a box skipped past the end of
    // the file may leave beyond it.
    let mut at: u64 = 0;
    let mut ftyp = false;
    while at < end {
        let start = usize::try_from(at).ok()?;
        let size = be_u32(bytes, start)?;
        let kind = bytes.get(start + 4..start + 8)?;
        at += 8;
        // The size of the box past its header; `u64::MAX` for a
        // box that runs to the end of the file.
        let size = match size {
            0 => u64::MAX,
            1 => {
                let large = be_u64(bytes, start + 8)?;
                at += 8;
                large.checked_sub(16)?
            }
            size => u64::from(size).checked_sub(8)?,
        };
        match kind {
            b"ftyp" => {
                let mut body = Boxes(file_box(bytes, &mut at, size)?);
                body.take(8)?;
                if !body.has_heif_brand() {
                    return None;
                }
                ftyp = true;
            }
            b"meta" => {
                if !ftyp {
                    return None;
                }
                let body = file_box(bytes, &mut at, size)?;
                return heif_meta_exif(bytes, Boxes(body));
            }
            _ if size == u64::MAX => at = end,
            _ => {
                i64::try_from(size).ok()?;
                at = at.checked_add(size)?;
            }
        }
    }
    None
}

/// The body of the file-level box at `at`, `size` bytes long
/// (`u64::MAX`: to the end of the file), with `at` moved past it.
fn file_box<'a>(bytes: &'a [u8], at: &mut u64, size: u64) -> Option<&'a [u8]> {
    let start = usize::try_from(*at).ok()?;
    let body = if size == u64::MAX {
        bytes.get(start..)?
    } else {
        bytes.get(start..start.checked_add(usize::try_from(size).ok()?)?)?
    };
    *at += body.len() as u64;
    Some(body)
}

/// Where an item's data is: how it is constructed (0, in the file;
/// 1, in the `meta` box's `idat`), the offset its extents start
/// from, and its extents as `iloc` holds them, `count` of them,
/// each an index, an offset and a length (0: to the end) of the
/// sizes `sizes` gives, in that order, each 0, 4 or 8.
struct ItemLocation<'a> {
    construction: u8,
    base: u64,
    sizes: [usize; 3],
    count: usize,
    extents: Boxes<'a>,
}

/// The Exif item named in an HEIF's `meta` box: the last `infe` of
/// type `Exif` names the item, the last `iloc` entry for it places
/// its data, and the last `idat` box holds it when it is built
/// there.
fn heif_meta_exif(bytes: &[u8], mut meta: Boxes) -> Option<Vec<u8>> {
    let (version, _) = meta.full_box()?;
    if version != 0 {
        return None;
    }
    let (mut idat, mut iloc, mut item) = (None, None, None);
    while !meta.0.is_empty() {
        let (kind, body) = meta.child()?;
        match kind {
            b"idat" => idat = Some(body.0),
            b"iinf" => heif_exif_item(body, &mut item)?,
            b"iloc" => iloc = Some(body),
            _ => {}
        }
    }
    let ItemLocation {
        construction,
        base,
        sizes: [index_size, offset_size, length_size],
        count,
        mut extents,
    } = heif_item_location(iloc?, item?)?;
    // Where the extents are: the file, or the `idat` box.
    let idat = match construction {
        0 => None,
        1 => Some(idat?),
        _ => return None,
    };
    let mut out = Vec::new();
    for _ in 0..count {
        extents.sized(index_size)?;
        let offset = base.checked_add(extents.sized(offset_size)?)?;
        let length = extents.sized(length_size)?;
        let extent = match idat {
            None => {
                // An extent that starts past the end and runs to
                // it is empty.
                let start = usize::try_from(offset).unwrap_or(usize::MAX);
                if length == 0 {
                    bytes.get(start.min(bytes.len())..)?
                } else {
                    let length = usize::try_from(length).ok()?;
                    bytes.get(start..start.checked_add(length)?)?
                }
            }
            Some(idat) => {
                let end = usize::try_from(offset.checked_add(length)?).ok()?;
                let start = usize::try_from(offset).ok()?;
                if length == 0 {
                    idat.get(start..)?
                } else {
                    idat.get(start..end)?
                }
            }
        };
        if out.len() + extent.len() > MAX_HEIF_EXIF_BYTES {
            return None;
        }
        out.extend_from_slice(extent);
    }
    Some(out)
}

/// Read an `iinf` box: the ID of its last `infe` of type `Exif`
/// goes to `item`. `None` for a box that does not parse.
fn heif_exif_item(mut iinf: Boxes, item: &mut Option<u32>) -> Option<()> {
    let (version, _) = iinf.full_box()?;
    let entries = if version == 0 {
        u32::from(iinf.u16()?)
    } else {
        iinf.u32()?
    };
    for _ in 0..entries {
        let (kind, mut infe) = iinf.child()?;
        if kind != b"infe" {
            continue;
        }
        let id = match infe.full_box()?.0 {
            2 => u32::from(infe.u16()?),
            3 => infe.u32()?,
            _ => return None,
        };
        // The item protection index, then the item type.
        infe.take(2)?;
        if infe.take(4)? == b"Exif" {
            *item = Some(id);
        }
    }
    Some(())
}

/// The location `iloc` gives `item`: its last entry for it. `None`
/// where the box does not parse, refers to another file, or gives
/// the item no location. kamadak-exif reads the extents of every
/// entry for the item and keeps the last entry's; this checks
/// each such entry's extents as that read does, sizes and length,
/// and passes over them, so the walk does work in proportion to
/// the box's size however many entries name the item.
fn heif_item_location(mut iloc: Boxes<'_>, item: u32) -> Option<ItemLocation<'_>> {
    let (version, _) = iloc.full_box()?;
    let sizes = usize::from(iloc.u16()?);
    let (offset_size, length_size, base_size) = (sizes >> 12, sizes >> 8 & 0xf, sizes >> 4 & 0xf);
    let index_size = if matches!(version, 1 | 2) {
        sizes & 0xf
    } else {
        0
    };
    let items = match version {
        0 | 1 => u32::from(iloc.u16()?),
        2 => iloc.u32()?,
        _ => return None,
    };
    let mut found = None;
    for _ in 0..items {
        let id = if version == 2 {
            iloc.u32()?
        } else {
            u32::from(iloc.u16()?)
        };
        let construction = if version == 0 {
            0
        } else {
            iloc.take(2)?[1] & 0xf
        };
        let data_reference = iloc.u16()?;
        if construction == 0 && data_reference != 0 {
            return None;
        }
        let base = iloc.sized(base_size)?;
        let count = usize::from(iloc.u16()?);
        let sizes = [index_size, offset_size, length_size];
        // At most (15 + 15 + 15) * 65,535.
        let extents = Boxes(iloc.take(sizes.iter().sum::<usize>() * count)?);
        if id == item {
            // kamadak-exif reads an extent's fields only at these
            // sizes.
            if count > 0 && !sizes.iter().all(|size| matches!(size, 0 | 4 | 8)) {
                return None;
            }
            found = Some(ItemLocation {
                construction,
                base,
                sizes,
                count,
                extents,
            });
        }
    }
    found
}

/// What is left of an ISOBMFF box's body, read from the front.
struct Boxes<'a>(&'a [u8]);

impl<'a> Boxes<'a> {
    /// The next `n` bytes, or `None` where fewer are left.
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let taken = self.0.get(..n)?;
        self.0 = &self.0[n..];
        Some(taken)
    }

    fn u16(&mut self) -> Option<u16> {
        be_u16(self.take(2)?, 0)
    }

    fn u32(&mut self) -> Option<u32> {
        be_u32(self.take(4)?, 0)
    }

    fn u64(&mut self) -> Option<u64> {
        be_u64(self.take(8)?, 0)
    }

    /// A field of `size` bytes: 0 (the field is absent and reads
    /// 0), 4 or 8. `None` for any other size.
    fn sized(&mut self, size: usize) -> Option<u64> {
        match size {
            0 => Some(0),
            4 => self.u32().map(u64::from),
            8 => self.u64(),
            _ => None,
        }
    }

    /// A full box's version and flags.
    fn full_box(&mut self) -> Option<(u32, u32)> {
        let word = self.u32()?;
        Some((word >> 24, word & 0x00FF_FFFF))
    }

    /// The next child box: its type and its body. A size of 0 runs
    /// to the end of the parent, and 1 states a 64-bit size.
    fn child(&mut self) -> Option<(&'a [u8], Boxes<'a>)> {
        let size = self.u32()?;
        let kind = self.take(4)?;
        let len = match size {
            0 => self.0.len(),
            1 => usize::try_from(self.u64()?).ok()?.checked_sub(16)?,
            size => (size as usize).checked_sub(8)?,
        };
        Some((kind, Boxes(self.take(len)?)))
    }

    /// Whether the compatible brands left in an `ftyp` body name an
    /// HEIF.
    fn has_heif_brand(&mut self) -> bool {
        while let Some(brand) = self.take(4) {
            if HEIF_BRANDS.iter().any(|b| b.as_slice() == brand) {
                return true;
            }
        }
        false
    }
}

fn be_u16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        bytes.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn be_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn be_u64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(
        bytes.get(at..at.checked_add(8)?)?.try_into().ok()?,
    ))
}

fn le_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}
