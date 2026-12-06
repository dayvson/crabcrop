//! The EXIF stream of every container the orientation is read
//! from, found where kamadak-exif's container reader finds it
//! (issue #865): on TIFF, PNG, WebP and HEIF files put together at
//! random, and broken at random, the orientation read is the one
//! that reader's read. And the bounds the orientation is read
//! within, and the work the walks do.

use super::*;

/// A PNG of `chunks` (type, data), each with a CRC of zeros,
/// which neither reader checks.
fn png(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in chunks {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(*kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0; 4]);
    }
    out
}

/// A WebP of `chunks` (FourCC, data), each of an odd size padded
/// to an even one, under a RIFF header that states their size.
fn webp(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut body = b"WEBP".to_vec();
    for (kind, data) in chunks {
        body.extend_from_slice(*kind);
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(data);
        if data.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// An ISOBMFF box of type `kind` around `body`.
fn iso_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

/// A full box: version and flags, then `body`.
fn full_box(kind: &[u8; 4], version: u8, body: &[u8]) -> Vec<u8> {
    iso_box(kind, &[&[version, 0, 0, 0][..], body].concat())
}

/// An HEIF whose Exif item, item 1, is `block` (its header offset
/// included), held in the `meta` box's `idat`.
fn heif(block: &[u8]) -> Vec<u8> {
    let ftyp = iso_box(b"ftyp", b"heic\0\0\0\0mif1heic");
    let infe = full_box(b"infe", 2, b"\0\x01\0\0Exif\0");
    let iinf = full_box(b"iinf", 0, &[&[0, 1][..], &infe].concat());
    // Version 1: offsets and lengths of 4 bytes, no base offset,
    // no index; item 1, built in the idat, one extent.
    let mut iloc = vec![0x44, 0x00, 0, 1, 0, 1, 0, 1, 0, 0, 0, 1];
    iloc.extend_from_slice(&0u32.to_be_bytes());
    iloc.extend_from_slice(&(block.len() as u32).to_be_bytes());
    let iloc = full_box(b"iloc", 1, &iloc);
    let idat = iso_box(b"idat", block);
    let meta = full_box(b"meta", 0, &[iinf, iloc, idat].concat());
    [ftyp, meta].concat()
}

/// The Exif item block of a TIFF stream: an offset of 0, then the
/// stream.
fn exif_block(tiff: &[u8]) -> Vec<u8> {
    [&[0, 0, 0, 0][..], tiff].concat()
}

/// A JPEG whose one EXIF segment, ahead of its first scan, holds
/// `tiff`.
fn jpeg(tiff: &[u8]) -> Vec<u8> {
    let exif = segment(0xE1, &[&b"Exif\0\0"[..], tiff].concat());
    [
        &[0xFF, 0xD8][..],
        &exif,
        &scan(&[1]),
        &[1, 2, 3, 0xFF, 0xD9],
    ]
    .concat()
}

/// TIFF data whose IFD0 holds an orientation of 6, then `pointers`
/// Exif pointers. Pointer `i` names unit `i` of one run of `run`
/// 12-byte units, read as an IFD of `run - i` entries, so every IFD
/// overlaps those after it (issue #865).
fn overlapping_ifds(pointers: usize, run: usize) -> Vec<u8> {
    assert!(pointers <= run && run < 65_536);
    let ifd0 = 8;
    let start = ifd0 + 2 + 12 * (1 + pointers) + 4;
    let mut t = vec![0u8; start + 12 * run + 8];
    t[..8].copy_from_slice(b"II*\0\x08\0\0\0");
    t[ifd0..ifd0 + 2].copy_from_slice(&((1 + pointers) as u16).to_le_bytes());
    let mut put = |at: usize, tag: u16, kind: u16, value: u32| {
        t[at..at + 2].copy_from_slice(&tag.to_le_bytes());
        t[at + 2..at + 4].copy_from_slice(&kind.to_le_bytes());
        t[at + 4..at + 8].copy_from_slice(&1u32.to_le_bytes());
        t[at + 8..at + 12].copy_from_slice(&value.to_le_bytes());
    };
    put(ifd0 + 2, 0x0112, 3, 6);
    for i in 0..pointers {
        put(ifd0 + 2 + 12 * (1 + i), 0x8769, 4, (start + 12 * i) as u32);
    }
    for j in 0..run {
        // Unit j: the entry count of the IFD at it, then, two
        // bytes in, an entry of every IFD at or before it.
        let unit = start + 12 * j;
        t[unit..unit + 2].copy_from_slice(&((run - j) as u16).to_le_bytes());
        t[unit + 2..unit + 4].copy_from_slice(&0x9000u16.to_le_bytes());
        t[unit + 4..unit + 6].copy_from_slice(&3u16.to_le_bytes());
        t[unit + 6..unit + 10].copy_from_slice(&1u32.to_le_bytes());
    }
    t
}

/// The stream put in each container: one entry, the orientation
/// as a SHORT, BYTE or LONG; two, the last of which is read; one
/// of a type or a count kamadak-exif reads no orientation from;
/// or a stream kamadak-exif does not read.
fn random_tiff(rng: &mut Rng) -> Vec<u8> {
    let little = rng.below(2) == 0;
    let value = 1 + rng.below(8) as u16;
    let short = |value: u16| {
        let short = if little {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        };
        [short[0], short[1], 0, 0]
    };
    match rng.below(8) {
        0 => tiff(little, &[(0x0112, 1, 1, [value as u8, 0, 0, 0])]),
        1 => {
            let long = if little {
                u32::from(value).to_le_bytes()
            } else {
                u32::from(value).to_be_bytes()
            };
            tiff(little, &[(0x0112, 4, 1, long)])
        }
        // A pointer that is not an integer: kamadak-exif refuses
        // the stream.
        2 => tiff(
            little,
            &[
                (0x0112, 3, 1, [0, value as u8, 0, 0]),
                (0x8769, 2, 1, [0; 4]),
            ],
        ),
        3 => tiff(
            little,
            &[(0x0112, 3, 1, short(1)), (0x0112, 3, 1, short(value))],
        ),
        4 => tiff(little, &[(0x0112, 2, 2, [b'0' + value as u8, 0, 0, 0])]),
        5 => tiff(little, &[(0x0112, 3, 0, [0; 4])]),
        _ => orientation_tiff(little, value),
    }
}

/// Random bytes, `len` of them at most.
fn junk(rng: &mut Rng, len: u64) -> Vec<u8> {
    (0..rng.below(len + 1))
        .map(|_| rng.below(256) as u8)
        .collect()
}

/// A PNG of a few chunks, among them none, one or two `eXIf`
/// chunks, ahead of the image data or past it.
fn random_png(rng: &mut Rng) -> Vec<u8> {
    let mut chunks: Vec<(&[u8; 4], Vec<u8>)> = vec![(b"IHDR", vec![0; 13])];
    for _ in 0..rng.below(4) {
        let kind = *rng.pick(&[b"tEXt", b"iCCP", b"IDAT", b"zTXt", b"IEND"]);
        chunks.push((kind, junk(rng, 40)));
    }
    for _ in 0..rng.below(3) {
        let at = rng.below(chunks.len() as u64 + 1) as usize;
        chunks.insert(at, (b"eXIf", random_tiff(rng)));
    }
    png(&chunks)
}

/// A WebP of a few chunks, some of an odd size, among them none,
/// one or two `EXIF` chunks; at times with a pad byte left out, or
/// a RIFF size that does not match the chunks.
fn random_webp(rng: &mut Rng) -> Vec<u8> {
    let mut chunks: Vec<(&[u8; 4], Vec<u8>)> = Vec::new();
    for _ in 0..1 + rng.below(4) {
        let kind = *rng.pick(&[b"VP8X", b"VP8 ", b"VP8L", b"ALPH", b"XMP ", b"ICCP"]);
        chunks.push((kind, junk(rng, 41)));
    }
    for _ in 0..rng.below(3) {
        let at = rng.below(chunks.len() as u64 + 1) as usize;
        chunks.insert(at, (b"EXIF", random_tiff(rng)));
    }
    let mut out = webp(&chunks);
    match rng.below(6) {
        // A RIFF size a few bytes off.
        0 => {
            let size = u32::from_le_bytes(out[4..8].try_into().unwrap());
            let off = rng.below(40) as u32;
            let size = if rng.below(2) == 0 {
                size.saturating_sub(off)
            } else {
                size + off
            };
            out[4..8].copy_from_slice(&size.to_le_bytes());
        }
        // The last pad byte left out, the size kept.
        1 if out.len().is_multiple_of(2) => {
            out.pop();
        }
        _ => {}
    }
    out
}

/// An HEIF whose `meta` box names an Exif item, among others, and
/// places it in the file or in its `idat`, in one extent or two,
/// through each version of the boxes that place it; at times with
/// boxes ahead of the `ftyp` box, a `meta` box ahead of it, or no
/// HEIF brand, and at times with an earlier Exif item, location or
/// `idat` box that the last one overrides.
fn random_heif(rng: &mut Rng) -> Vec<u8> {
    let tiff = random_tiff(rng);
    // The block's header offset, and the bytes it skips.
    let skip = if rng.below(3) == 0 { rng.below(6) } else { 0 } as usize;
    let mut block = (skip as u32).to_be_bytes().to_vec();
    block.extend(std::iter::repeat_n(0xAA, skip));
    block.extend_from_slice(&tiff);
    if rng.below(12) == 0 {
        // An offset past the block.
        let past = block.len() as u32;
        block[..4].copy_from_slice(&past.to_be_bytes());
    }
    let brands: &[u8] = rng.pick(&[
        &b"heicmif1heic"[..],
        &b"avifavifmsf1"[..],
        &b"heicheicmiaf"[..],
        &b"mif1"[..],
        &b""[..],
    ]);
    let ftyp = iso_box(b"ftyp", &[&b"heic\0\0\0\0"[..], brands].concat());
    let iloc_version = rng.below(3) as u8;
    let in_idat = iloc_version > 0 && rng.below(2) == 0;
    let split = block.len() > 8 && rng.below(3) == 0;
    let base_size: usize = if iloc_version > 0 && rng.below(3) == 0 {
        4
    } else {
        0
    };
    // Index fields from version 1 on; now and then a length size
    // kamadak-exif reads no extent at, which fails its read.
    let index_size: usize = if iloc_version > 0 {
        *rng.pick(&[0, 0, 4, 8])
    } else {
        0
    };
    let offset_size: usize = *rng.pick(&[4, 8]);
    let length_size: usize = *rng.pick(&[4, 8, 4, 4, 8, 4, 4, 8, 4, 2]);
    let infe_version = *rng.pick(&[2u8, 3, 2, 2, 1]);
    let exif_id: u32 = 1 + rng.below(3) as u32;
    // An earlier item of type Exif, item 1; an earlier location
    // of the Exif item, one byte long; an earlier `idat` box.
    let decoy_item = exif_id > 1 && rng.below(3) == 0;
    let decoy_location = rng.below(4) == 0;
    let decoy_idat = in_idat && rng.below(4) == 0;
    let sized = |value: u64, size: usize| -> Vec<u8> {
        match size {
            4 => (value as u32).to_be_bytes().to_vec(),
            8 => value.to_be_bytes().to_vec(),
            _ => Vec::new(),
        }
    };
    // The `meta` box, its item data at `data_at` in the file (or
    // in its `idat`).
    let meta = |data_at: u64| -> Vec<u8> {
        let mut entries = Vec::new();
        let mut infes = Vec::new();
        for id in 1..=3u32 {
            let kind: &[u8; 4] = if id == exif_id || (id == 1 && decoy_item) {
                b"Exif"
            } else {
                b"hvc1"
            };
            let mut body = if infe_version == 3 {
                id.to_be_bytes().to_vec()
            } else {
                (id as u16).to_be_bytes().to_vec()
            };
            body.extend_from_slice(&[0, 0]);
            body.extend_from_slice(kind);
            body.push(0);
            infes.extend(full_box(b"infe", infe_version, &body));
        }
        let iinf = full_box(b"iinf", 0, &[&[0, 3][..], &infes].concat());
        let base = if base_size > 0 { data_at.min(3) } else { 0 };
        let extents: Vec<(u64, u64)> = if split {
            let half = block.len() as u64 / 2;
            vec![
                (data_at - base, half),
                (data_at - base + half, block.len() as u64 - half),
            ]
        } else if rng_free_length(exif_id) {
            // A length of 0: to the end of the file or the idat.
            vec![(data_at - base, 0)]
        } else {
            vec![(data_at - base, block.len() as u64)]
        };
        let sizes =
            ((offset_size << 12) | (length_size << 8) | (base_size << 4) | index_size) as u16;
        entries.extend_from_slice(&sizes.to_be_bytes());
        let items: Vec<(u32, bool)> = decoy_location
            .then_some((exif_id, true))
            .into_iter()
            .chain((1..=3).map(|id| (id, false)))
            .collect();
        if iloc_version == 2 {
            entries.extend_from_slice(&(items.len() as u32).to_be_bytes());
        } else {
            entries.extend_from_slice(&(items.len() as u16).to_be_bytes());
        }
        for (id, decoy) in items {
            if iloc_version == 2 {
                entries.extend_from_slice(&id.to_be_bytes());
            } else {
                entries.extend_from_slice(&(id as u16).to_be_bytes());
            }
            let construction = u16::from(id == exif_id && in_idat);
            if iloc_version > 0 {
                entries.extend_from_slice(&construction.to_be_bytes());
            }
            entries.extend_from_slice(&[0, 0]);
            entries.extend(sized(base, base_size));
            let these: &[(u64, u64)] = if id == exif_id && !decoy {
                &extents
            } else {
                &[(0, 1)]
            };
            entries.extend_from_slice(&(these.len() as u16).to_be_bytes());
            for &(offset, length) in these {
                entries.extend(sized(0, index_size));
                entries.extend(sized(offset, offset_size));
                entries.extend(sized(length, length_size));
            }
        }
        let iloc = full_box(b"iloc", iloc_version, &entries);
        let hdlr = full_box(b"hdlr", 0, b"\0\0\0\0pict\0\0\0\0\0\0\0\0\0\0\0\0\0");
        let mut children = vec![hdlr, iinf, iloc];
        let at = rng_order(exif_id, children.len());
        children.rotate_left(at);
        if decoy_idat {
            children.insert(1, iso_box(b"idat", b"\0\0\0\0II*\0"));
        }
        if in_idat {
            children.push(iso_box(b"idat", &block));
        }
        full_box(b"meta", 0, &children.concat())
    };
    // Boxes ahead of the `ftyp` box: a free box, at times one past
    // what the container sniff reads.
    let lead = match rng.below(8) {
        0 => iso_box(b"free", &[0; 4200]),
        1 => iso_box(b"free", &junk(rng, 30)),
        _ => Vec::new(),
    };
    let head = if rng.below(10) == 0 {
        // A `meta` box ahead of the `ftyp` box.
        [lead, meta(0), ftyp].concat()
    } else {
        [lead, ftyp].concat()
    };
    if in_idat {
        let meta = meta(0);
        [head, meta, iso_box(b"mdat", b"pixels")].concat()
    } else {
        // The item data sits in an `mdat` box after the `meta` box,
        // whose length its offsets do not change.
        let meta_len = meta(0).len() as u64;
        let data_at = head.len() as u64 + meta_len + 8;
        let meta = meta(data_at);
        [head, meta, iso_box(b"mdat", &block)].concat()
    }
}

/// Whether the Exif item's one extent runs to the end, in place of
/// stating its length: decided by the item's ID, so the two
/// `meta` boxes built for one file agree.
fn rng_free_length(exif_id: u32) -> bool {
    exif_id == 3
}

/// How far the `meta` box's children are rotated: decided by the
/// item's ID, so the two `meta` boxes built for one file agree.
fn rng_order(exif_id: u32, children: usize) -> usize {
    exif_id as usize % children
}

/// A TIFF file: its stream alone, or with bytes after it.
fn random_tiff_file(rng: &mut Rng) -> Vec<u8> {
    let mut out = random_tiff(rng);
    out.extend(junk(rng, 20));
    out
}

/// Break `bytes` at random: cut them short, or change one byte.
fn break_at_random(rng: &mut Rng, bytes: &mut Vec<u8>) {
    match rng.below(5) {
        0 => {
            let len = rng.below(bytes.len() as u64 + 1) as usize;
            bytes.truncate(len);
        }
        1 if !bytes.is_empty() => {
            let at = rng.below(bytes.len() as u64) as usize;
            bytes[at] = rng.below(256) as u8;
        }
        _ => {}
    }
}

/// On every container put together at random, whole or broken,
/// the orientation read is the one kamadak-exif's container reader
/// read, and each kind of container, and each orientation, comes
/// up.
#[test]
fn the_exif_stream_is_found_where_kamadak_exif_s_reader_finds_it() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut read = [[0usize; 2]; 4];
    for round in 0..8_000 {
        let kind = round % 4;
        let mut bytes = match kind {
            0 => random_tiff_file(&mut rng),
            1 => random_png(&mut rng),
            2 => random_webp(&mut rng),
            _ => random_heif(&mut rng),
        };
        break_at_random(&mut rng, &mut bytes);
        let main = orientation_read_whole(&bytes);
        assert_eq!(
            exif_orientation(&bytes),
            main,
            "round {round}, container {kind}: {bytes:02x?}"
        );
        read[kind][usize::from(main.is_some())] += 1;
    }
    for (kind, [none, some]) in read.iter().enumerate() {
        assert!(
            *none > 200 && *some > 200,
            "container {kind}: {some} read an orientation, {none} did not"
        );
    }
}

/// Every source in the repository's corpora that is not a JPEG
/// (whose walk differs past the first scan, issue #788) reads the
/// orientation kamadak-exif's container reader read.
#[test]
fn the_corpus_reads_the_orientation_kamadak_exif_s_reader_read() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut read = 0;
    for dir in [
        "tests/functional/corpus",
        "benchmark/fixtures",
        "tests/fixtures",
        "test-fixtures",
    ] {
        for entry in std::fs::read_dir(root.join(dir)).unwrap() {
            let path = entry.unwrap().path();
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            if bytes.starts_with(&[0xFF, 0xD8]) {
                continue;
            }
            assert_eq!(
                exif_orientation(&bytes),
                orientation_read_whole(&bytes),
                "{}",
                path.display()
            );
            read += 1;
        }
    }
    assert!(read >= 20, "only {read} sources found");
}

/// A stream is read within the walk's bounds and not past them
/// (issue #865): 64 IFDs, and as many entries together as one IFD
/// can hold. kamadak-exif reads all of these streams. The reduced
/// scale decode's first look reads the same.
#[test]
fn an_exif_stream_past_the_walk_s_bounds_is_not_read() {
    for (pointers, run, within) in [
        // 64 IFDs: IFD0 and 63 it points to.
        (63, 63, true),
        (64, 64, false),
        // 59,966 entries, then 65,957.
        (10, 6_000, true),
        (11, 6_000, false),
    ] {
        let stream = overlapping_ifds(pointers, run);
        let file = png(&[(b"IHDR", vec![0; 13]), (b"eXIf", stream.clone())]);
        assert_eq!(
            orientation_read_whole(&file),
            Some(6),
            "{pointers} over {run}"
        );
        let expected = within.then_some(6);
        assert_eq!(exif_orientation(&file), expected, "{pointers} over {run}");
        assert_eq!(
            crate::color::tiff_orientation(&stream),
            expected,
            "{pointers} over {run}"
        );
    }
}

/// The overlapping layout of issue #865 at the size one JPEG
/// segment holds (2,700 IFDs over one run of 2,700 entries, 3.6
/// million entries in all, which kamadak-exif took 1.3 seconds and
/// 280 MB to collect) is screened out in every container, after a
/// walk of 65,535 entries at most.
#[test]
fn the_overlapping_ifd_layout_is_screened_out_in_every_container() {
    let stream = overlapping_ifds(2_700, 2_700);
    let files = [
        ("TIFF", stream.clone()),
        ("JPEG", jpeg(&stream)),
        (
            "PNG",
            png(&[(b"IHDR", vec![0; 13]), (b"eXIf", stream.clone())]),
        ),
        (
            "WebP",
            webp(&[(b"VP8L", vec![0; 5]), (b"EXIF", stream.clone())]),
        ),
        ("HEIF", heif(&exif_block(&stream))),
    ];
    let started = std::time::Instant::now();
    for (name, file) in &files {
        assert_eq!(
            exif_stream::exif_stream(file).as_deref(),
            Some(&stream[..]),
            "{name}"
        );
        assert_eq!(exif_orientation(file), None, "{name}");
    }
    assert_eq!(crate::color::tiff_orientation(&stream), None);
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(2), "{took:?}");
}

/// An HEIF's Exif item is read up to the 131,070 bytes
/// kamadak-exif reads of one, and not past them.
#[test]
fn an_heif_exif_item_is_read_up_to_kamadak_exif_s_bound() {
    for (len, read) in [(131_070, true), (131_071, false)] {
        let mut block = exif_block(&orientation_tiff(true, 6));
        block.resize(len, 0);
        let file = heif(&block);
        assert_eq!(orientation_read_whole(&file), read.then_some(6), "{len}");
        assert_eq!(exif_orientation(&file), read.then_some(6), "{len}");
    }
}

/// An HEIF whose `iloc` box names the Exif item in each of its
/// 65,535 entries, each with 65,535 extents of no bytes (every
/// field size 0), is walked in time in proportion to its size
/// (issue #865). kamadak-exif reads every extent of every entry
/// for the item, 4.3 billion of them here, and uses the last
/// entry's; the walk checks each entry and reads only the last.
/// Its first extent, the whole file, is past the item bound.
#[test]
fn an_heif_iloc_box_naming_its_exif_item_again_and_again_is_walked_once() {
    let ftyp = iso_box(b"ftyp", b"heic\0\0\0\0mif1heic");
    let infe = full_box(b"infe", 2, b"\0\x01\0\0Exif\0");
    let iinf = full_box(b"iinf", 0, &[&[0, 1][..], &infe].concat());
    let mut entries = vec![0, 0];
    entries.extend_from_slice(&u16::MAX.to_be_bytes());
    for _ in 0..u16::MAX {
        // Item 1, data reference 0, 65,535 extents.
        entries.extend_from_slice(&[0, 1, 0, 0, 0xFF, 0xFF]);
    }
    let iloc = full_box(b"iloc", 0, &entries);
    let meta = full_box(b"meta", 0, &[iinf, iloc].concat());
    let file = [ftyp, meta].concat();
    let started = std::time::Instant::now();
    assert_eq!(exif_stream::exif_stream(&file), None);
    assert_eq!(exif_orientation(&file), None);
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(1), "{took:?}");
}
