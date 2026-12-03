//! The walk the coefficient charge reads a JPEG's frame header
//! and first scan header with ([`frame_sampling`]), against
//! zune-jpeg's own header reader, and the walk the EXIF
//! orientation is found by ([`jpeg_exif`]), against
//! kamadak-exif's, on headers put together at random from the
//! segments, fill bytes, stray bytes and lengths those readers
//! take.

use super::*;

mod containers;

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

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

fn segment(code: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0xFF, code];
    out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// A frame header of type `code`, components 1, 2 and so on at
/// `factors`, all on quantization table 0.
fn frame(code: u8, width: u16, height: u16, factors: &[u8]) -> Vec<u8> {
    let mut payload = vec![8];
    payload.extend_from_slice(&height.to_be_bytes());
    payload.extend_from_slice(&width.to_be_bytes());
    payload.push(factors.len() as u8);
    for (id, factors) in (1..).zip(factors) {
        payload.extend_from_slice(&[id, *factors, 0]);
    }
    segment(code, &payload)
}

/// A scan header for the components `ids`.
fn scan(ids: &[u8]) -> Vec<u8> {
    let mut payload = vec![ids.len() as u8];
    for id in ids {
        payload.extend_from_slice(&[*id, 0]);
    }
    payload.extend_from_slice(&[0, 63, 0]);
    segment(0xDA, &payload)
}

/// A quantization table and the two Huffman tables the scan
/// names, then the first scan header for the components `ids`,
/// a few bytes of its data and the end of the image.
fn tables_and_first_scan(ids: &[u8]) -> Vec<u8> {
    let mut out = segment(0xDB, &[&[0u8][..], &[1u8; 64][..]].concat());
    let mut table = vec![0x00];
    let mut counts = [0u8; 16];
    counts[1] = 1;
    table.extend_from_slice(&counts);
    table.push(0);
    out.extend(segment(0xC4, &table));
    table[0] = 0x10;
    out.extend(segment(0xC4, &table));
    out.extend(scan(ids));
    out.extend_from_slice(&[0, 0, 0, 0, 0xFF, 0xD9]);
    out
}

/// A random piece of header: a segment of a kind zune-jpeg
/// reads, which may carry one of the `decoys` in its payload,
/// fill bytes, stray bytes, a stuffed zero, a length a few bytes
/// off, or a decoy on its own.
fn piece(rng: &mut Rng, decoys: &[Vec<u8>]) -> Vec<u8> {
    let carry = |prefix: &[u8], rng: &mut Rng| -> Vec<u8> {
        let mut payload = prefix.to_vec();
        for _ in 0..rng.below(3) {
            payload.push(*rng.pick(&[0u8, 0xFF, 0x12]));
        }
        if rng.below(4) != 0 {
            payload.extend_from_slice(rng.pick(decoys));
        }
        for _ in 0..rng.below(3) {
            payload.push(*rng.pick(&[0u8, 0xFF, 0xD9]));
        }
        payload
    };
    match rng.below(24) {
        0 => segment(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0"),
        // An APP0 segment of length 6, which zune-jpeg reads a
        // byte past.
        1 => [&[0xFF, 0xE0, 0, 6][..], &carry(b"JFIF", rng)[..4]].concat(),
        2 => segment(0xE0, &carry(b"", rng)),
        3 => segment(0xE1, &carry(b"Exif\0\0", rng)),
        4 => segment(0xE1, &carry(b"http://ns.adobe.com/xap/1.0/\0", rng)),
        5 => segment(
            0xE1,
            &carry(
                &[&b"http://ns.adobe.com/xmp/extension/\0"[..], &[7u8; 40][..]].concat(),
                rng,
            ),
        ),
        6 => segment(0xE2, &carry(b"ICC_PROFILE\0\x01\x01", rng)),
        7 => segment(0xE2, &carry(b"urn:iso:std:iso:ts:21496:-1\0", rng)),
        8 => segment(0xE2, &carry(b"MPF\0", rng)),
        9 => segment(0xED, &carry(b"Photoshop 3.0\0", rng)),
        10 => segment(0xEE, &carry(b"Adobe\0\x64\0\0\0\0\x01", rng)),
        11 => segment(0xFE, &carry(b"", rng)),
        // Codes zune-jpeg steps over by their length: other
        // application segments, the frame headers it does not
        // decode, markers that stand alone in a scan.
        12 => {
            let code = *rng.pick(&[
                0xE5u8, 0xEF, 0xF0, 0xFD, 0xC3, 0xC5, 0xC8, 0xCB, 0xCF, 0xD0, 0xD7, 0xD8, 0x01,
                0x02, 0xBF, 0xDE, 0xDF,
            ]);
            segment(code, &carry(b"", rng))
        }
        13 => segment(0xDD, &[0, 16]),
        14 => vec![0xFF],
        15 => vec![*rng.pick(&[0u8, 0x12, 0xC2, 0xD8])],
        16 => vec![0xFF, 0x00],
        17 => rng.pick(decoys).clone(),
        18 => {
            let code = *rng.pick(&[0xE1u8, 0xFE, 0xE5, 0xE0]);
            let mut off = segment(code, &carry(b"Exif\0\0", rng));
            let length = i32::from(u16::from_be_bytes([off[2], off[3]]));
            let length = (length + rng.below(7) as i32 - 3).clamp(0, 65535) as u16;
            off[2..4].copy_from_slice(&length.to_be_bytes());
            off
        }
        19 => segment(0xDB, &[&[1u8][..], &[1u8; 64][..]].concat()),
        20 => vec![0xFF, 0xFF],
        21 => [
            &[0xFF, 0xE0, 0, 6, 1, 2, 3, 4][..],
            &[*rng.pick(&[0xFFu8, 0x00, 0xC2])][..],
        ]
        .concat(),
        22 => segment(0xE0, &carry(b"AVI1\0", rng)),
        _ => segment(0xE1, &carry(b"Exif\0\0", rng)),
    }
}

#[test]
fn the_frame_walk_reads_the_headers_zune_jpeg_reads() {
    // The real frame is 2000x1500 at 4:2:0, progressive or
    // sequential, and its first scan carries one component or
    // all three. Decoy frame headers state other sizes and
    // factors, and decoy scan headers name a component no frame
    // has, so zune-jpeg refuses any file whose first scan it
    // reads from a decoy: every file it reads, it read the real
    // first scan of. Wherever the walk reads a frame, it must be
    // the frame zune-jpeg read, and wherever it reads a first
    // scan, the real one.
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let (mut read, mut to_the_scan, mut to_the_frame, mut stopped) = (0, 0, 0, 0);
    for _ in 0..40_000 {
        let first_scan: &[u8] = if rng.below(2) == 0 { &[1] } else { &[1, 2, 3] };
        let decoys = [
            frame(
                0xC2,
                1000 + rng.below(50) as u16,
                900 + rng.below(50) as u16,
                &[*rng.pick(&[0x11u8, 0x22, 0x21]), 0x11, 0x11],
            ),
            scan(&[9]),
            scan(&[9, 1, 2]),
        ];
        let mut bytes = vec![0xFF, 0xD8];
        for _ in 0..rng.below(6) {
            bytes.extend(piece(&mut rng, &decoys));
        }
        bytes.extend(frame(
            *rng.pick(&[0xC2u8, 0xC0]),
            2000,
            1500,
            &[0x22, 0x11, 0x11],
        ));
        for _ in 0..rng.below(3) {
            bytes.extend(piece(&mut rng, &decoys));
        }
        bytes.extend(tables_and_first_scan(first_scan));
        let mut zune = zune_jpeg::JpegDecoder::new_with_options(
            zune_core::bytestream::ZCursor::new(&bytes[..]),
            zune_jpeg_options(),
        );
        if zune.decode_headers().is_err() {
            continue;
        }
        read += 1;
        let (width, height) = zune.dimensions().unwrap();
        let Some(walked) = frame_sampling(&bytes) else {
            stopped += 1;
            continue;
        };
        assert_eq!(
            (usize::from(walked.width), usize::from(walked.height)),
            (width, height),
            "the walk read another frame: {bytes:02X?}"
        );
        match walked.first_scan {
            Some(components) => {
                assert_eq!(
                    components,
                    first_scan.len(),
                    "the walk read another first scan: {bytes:02X?}"
                );
                to_the_scan += 1;
            }
            None => to_the_frame += 1,
        }
    }
    // Visible under `--nocapture`; captured in the gate.
    eprintln!(
        "zune-jpeg read {read} headers; the walk read the same frame and first scan for \
         {to_the_scan}, the same frame alone for {to_the_frame}, and stopped short of the \
         frame for {stopped}"
    );
    assert!(
        to_the_scan > read / 4,
        "too few walks reached the first scan: {to_the_scan} of {read}"
    );
}

/// main's reading of a source's EXIF orientation, before issue
/// #788: kamadak-exif's container reader, whose JPEG walk goes on
/// through the scan data to the end of the image.
fn orientation_read_whole(bytes: &[u8]) -> Option<u32> {
    let exif = exif::Reader::new()
        .read_from_container(&mut std::io::Cursor::new(bytes))
        .ok()?;
    exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?
        .value
        .get_uint(0)
}

/// TIFF data with one IFD of `entries` (tag, type, count, value
/// field), in either byte order, and no next IFD.
fn tiff(little: bool, entries: &[(u16, u16, u32, [u8; 4])]) -> Vec<u8> {
    let u16b = |v: u16| {
        if little {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        }
    };
    let u32b = |v: u32| {
        if little {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        }
    };
    let mut out = if little {
        b"II*\0".to_vec()
    } else {
        b"MM\0*".to_vec()
    };
    out.extend_from_slice(&u32b(8));
    out.extend_from_slice(&u16b(entries.len() as u16));
    for &(tag, kind, count, value) in entries {
        out.extend_from_slice(&u16b(tag));
        out.extend_from_slice(&u16b(kind));
        out.extend_from_slice(&u32b(count));
        out.extend_from_slice(&value);
    }
    out.extend_from_slice(&[0; 4]);
    out
}

/// TIFF data whose one entry is the orientation `value`, as a
/// SHORT, in either byte order.
fn orientation_tiff(little: bool, value: u16) -> Vec<u8> {
    let short = if little {
        value.to_le_bytes()
    } else {
        value.to_be_bytes()
    };
    tiff(little, &[(0x0112, 3, 1, [short[0], short[1], 0, 0])])
}

/// A first scan header, some coded data (stuffed zeros and
/// restart markers among it, no other marker) and the end of
/// the image.
fn first_scan_and_data(rng: &mut Rng) -> Vec<u8> {
    let mut out = scan(&[1, 2, 3]);
    for _ in 0..rng.below(200) {
        match rng.below(8) {
            0 => out.extend_from_slice(&[0xFF, 0x00]),
            1 => out.extend_from_slice(&[0xFF, 0xD0 + rng.below(8) as u8]),
            _ => out.push(rng.below(255) as u8),
        }
    }
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

/// The EXIF walk that stops at the first scan (issue #788) finds
/// the orientation main's reader found, on JPEG headers put
/// together at random: EXIF segments carrying orientations in
/// both byte orders, of other types, broken TIFF data and none,
/// XMP and other APP1 segments ahead of them, fill bytes, stray
/// bytes, stuffed zeros and lengths a few bytes off, so the two
/// walks also agree where a file throws them out of step. No
/// segment follows the first scan here; one that does is the
/// one difference (see the next test).
#[test]
fn the_exif_walk_reads_the_orientation_main_read() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let decoys = [
        orientation_tiff(true, 6),
        orientation_tiff(false, 3),
        orientation_tiff(true, 8),
        orientation_tiff(false, 42),
        // A LONG orientation, which kamadak-exif reads too.
        tiff(true, &[(0x0112, 4, 1, 5u32.to_le_bytes())]),
        // An orientation with no values.
        tiff(false, &[(0x0112, 3, 0, [0, 6, 0, 0])]),
        // An EXIF IFD pointer past the end: kamadak-exif refuses
        // the whole segment.
        tiff(
            true,
            &[
                (0x0112, 3, 1, [7, 0, 0, 0]),
                (0x8769, 4, 1, 4000u32.to_le_bytes()),
            ],
        ),
        b"II*\0\xff\xff\0\0".to_vec(),
    ];
    let (mut files, mut oriented) = (0, 0);
    for _ in 0..40_000 {
        let mut bytes = vec![0xFF, 0xD8];
        for _ in 0..rng.below(6) {
            bytes.extend(piece(&mut rng, &decoys));
            if rng.below(4) == 0 {
                let tiff = rng.pick(&decoys);
                bytes.extend(segment(0xE1, &[&b"Exif\0\0"[..], &tiff[..]].concat()));
            }
        }
        bytes.extend(frame(0xC0, 64, 48, &[0x22, 0x11, 0x11]));
        for _ in 0..rng.below(3) {
            bytes.extend(piece(&mut rng, &decoys));
        }
        bytes.extend(first_scan_and_data(&mut rng));
        let want = orientation_read_whole(&bytes);
        assert_eq!(exif_orientation(&bytes), want, "{bytes:02X?}");
        files += 1;
        oriented += usize::from(want.is_some());
    }
    // Visible under `--nocapture`; captured in the gate.
    eprintln!("{files} files, {oriented} of them with an orientation main read");
    assert!(
        oriented > files / 5,
        "too few files carried an orientation: {oriented} of {files}"
    );
}

/// What the walk reads where an EXIF segment sits elsewhere than
/// right after the start of the image: past an XMP segment and
/// a JFIF one, the second of two EXIF segments (never: the first
/// one counts, readable or not), and after the first scan, which
/// main's reader walked to and this one does not (issue #788).
/// No encoder writes metadata past the first scan, and the
/// metadata a render keeps is read only up to it.
#[test]
fn the_exif_walk_takes_the_first_segment_ahead_of_the_scan() {
    let mut rng = Rng(0x0DDB_A11C_0FFE_E000);
    let exif = |tiff: Vec<u8>| segment(0xE1, &[&b"Exif\0\0"[..], &tiff[..]].concat());
    let xmp = segment(
        0xE1,
        b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta><tiff:Orientation>6</tiff:Orientation>",
    );
    let jfif = segment(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
    let frame = frame(0xC0, 64, 48, &[0x22, 0x11, 0x11]);
    let jpeg = |head: &[&[u8]], tail: &[&[u8]], rng: &mut Rng| {
        let mut bytes = vec![0xFF, 0xD8];
        head.iter().for_each(|piece| bytes.extend_from_slice(piece));
        bytes.extend_from_slice(&frame);
        let scan = first_scan_and_data(rng);
        // The tail goes between the scan data and the end of the
        // image, where a second scan would start.
        bytes.extend_from_slice(&scan[..scan.len() - 2]);
        tail.iter().for_each(|piece| bytes.extend_from_slice(piece));
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        bytes
    };
    let six = exif(orientation_tiff(true, 6));
    let three = exif(orientation_tiff(false, 3));
    let broken = exif(b"II*\0\xff\xff\0\0".to_vec());
    // The segments ahead of the frame header, the segments after
    // the first scan, what main read and what is read now.
    type Case<'a> = (&'a [&'a [u8]], &'a [&'a [u8]], Option<u32>, Option<u32>);
    let cases: [Case<'_>; 7] = [
        (&[&six], &[], Some(6), Some(6)),
        (&[&jfif, &xmp, &six], &[], Some(6), Some(6)),
        (&[&xmp], &[], None, None),
        (&[&three, &six], &[], Some(3), Some(3)),
        (&[&broken, &six], &[], None, None),
        (&[&jfif], &[&six], Some(6), None),
        (&[&three], &[&six], Some(3), Some(3)),
    ];
    for (head, tail, main, now) in cases {
        let bytes = jpeg(head, tail, &mut rng);
        assert_eq!(orientation_read_whole(&bytes), main, "{bytes:02X?}");
        assert_eq!(exif_orientation(&bytes), now, "{bytes:02X?}");
    }
    // A file cut short anywhere ahead of its EXIF segment's end
    // has no orientation, as before.
    let bytes = jpeg(&[&jfif, &six], &[], &mut rng);
    let end = 2 + jfif.len() + six.len();
    for cut in 0..end {
        assert_eq!(exif_orientation(&bytes[..cut]), None, "cut at {cut}");
        assert_eq!(orientation_read_whole(&bytes[..cut]), None, "cut at {cut}");
    }
}

/// Every JPEG in the repository's corpora (the functional corpus,
/// which the upgrade corpus renders, the benchmark sources and
/// the test fixtures) reads the orientation main read.
#[test]
fn the_corpus_jpegs_read_the_orientation_main_read() {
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
            if !bytes.starts_with(&[0xFF, 0xD8]) {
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
    assert!(read >= 40, "only {read} JPEGs found");
}

/// The walk finds the orientation in every layout a JPEG's
/// header can put ahead of the EXIF segment, and stays bounded
/// on headers that break off (issue #788). Each file is held to
/// the orientation main's reader read, and to the one named
/// here: the EXIF segment after a JFIF segment, an XMP packet,
/// an ICC profile, a quantization table, a Huffman table or the
/// frame header; after fill bytes, and after restart and TEM
/// markers, which stand alone; TIFF data in either byte order;
/// the orientation in the first image's directory, never the
/// thumbnail's; the first scan of a progressive file, with more
/// scans after it. A segment with a length of 0 or 1, one that
/// runs past the end of the file, and an end of image or a
/// second start of image ahead of the EXIF segment leave no
/// orientation, on both readers. The one difference is a
/// segment past the first scan: between two progressive scans
/// or ahead of the end of the image.
#[test]
fn the_exif_walk_finds_the_segment_in_every_layout_ahead_of_the_scan() {
    let exif = |tiff: Vec<u8>| segment(0xE1, &[&b"Exif\0\0"[..], &tiff[..]].concat());
    let six = exif(orientation_tiff(true, 6));
    let six_be = exif(orientation_tiff(false, 6));
    let jfif = segment(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
    let xmp = segment(
        0xE1,
        b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta><tiff:Orientation>3</tiff:Orientation>",
    );
    let icc = segment(
        0xE2,
        &[&b"ICC_PROFILE\0\x01\x01"[..], &[0x5A; 40][..]].concat(),
    );
    let dqt = segment(0xDB, &[&[0u8][..], &[1u8; 64][..]].concat());
    let mut table = vec![0x00];
    table.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    table.push(0);
    let dht = segment(0xC4, &table);
    let sof = frame(0xC0, 64, 48, &[0x22, 0x11, 0x11]);
    let sof2 = frame(0xC2, 64, 48, &[0x22, 0x11, 0x11]);
    // A first image directory with no orientation and a second,
    // the thumbnail's, with one; and the two with different ones.
    let ifds = |little: bool, first: Option<u16>, second: u16| {
        let short = |v: u16| {
            let b = if little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            };
            [b[0], b[1], 0, 0]
        };
        let entry = match first {
            Some(v) => (0x0112, 3, 1, short(v)),
            None => (0x0131, 2, 4, *b"Abc\0"),
        };
        let mut data = tiff(little, &[entry]);
        // Point IFD0's next-IFD field at a second directory.
        let next = data.len() as u32;
        let at = data.len() - 4;
        data[at..].copy_from_slice(&if little {
            next.to_le_bytes()
        } else {
            next.to_be_bytes()
        });
        let second = tiff(little, &[(0x0112, 3, 1, short(second))]);
        data.extend_from_slice(&second[8..]);
        data
    };
    let ifd1_only = exif(ifds(false, None, 6));
    let ifd1_only_le = exif(ifds(true, None, 6));
    let ifd0_3_ifd1_6 = exif(ifds(true, Some(3), 6));
    // A scan header, some coded data with stuffed zeros and a
    // restart marker in it, and nothing after.
    let scan_data = [
        &scan(&[1, 2, 3])[..],
        &[1, 2, 0xFF, 0x00, 3, 0xFF, 0xD3, 4][..],
    ]
    .concat();
    type Case<'a> = (&'a str, Vec<&'a [u8]>, Option<u32>, Option<u32>);
    let cases: Vec<Case<'_>> = vec![
        ("after JFIF", vec![&jfif, &six], Some(6), Some(6)),
        ("after XMP", vec![&jfif, &xmp, &six], Some(6), Some(6)),
        ("after ICC", vec![&jfif, &icc, &six], Some(6), Some(6)),
        ("after DQT", vec![&dqt, &six], Some(6), Some(6)),
        ("after DHT", vec![&dqt, &sof, &dht, &six], Some(6), Some(6)),
        ("after SOF", vec![&dqt, &sof, &six], Some(6), Some(6)),
        ("big-endian", vec![&jfif, &six_be], Some(6), Some(6)),
        (
            "fill bytes",
            vec![&jfif, b"\xFF\xFF\xFF", &six],
            Some(6),
            Some(6),
        ),
        (
            "stray bytes",
            vec![&jfif, b"\x00\x12", &six],
            Some(6),
            Some(6),
        ),
        (
            "RST and TEM",
            vec![&jfif, b"\xFF\xD0\xFF\x01\xFF\xD7", &six],
            Some(6),
            Some(6),
        ),
        ("IFD1 only", vec![&jfif, &ifd1_only], None, None),
        ("IFD1 only, little-endian", vec![&ifd1_only_le], None, None),
        ("IFD0 3, IFD1 6", vec![&ifd0_3_ifd1_6], Some(3), Some(3)),
        (
            "length 0",
            vec![&jfif, b"\xFF\xE5\x00\x00", &six],
            None,
            None,
        ),
        (
            "length 1",
            vec![&jfif, b"\xFF\xE5\x00\x01", &six],
            None,
            None,
        ),
        ("EOI first", vec![&jfif, b"\xFF\xD9", &six], None, None),
        ("SOI again", vec![&jfif, b"\xFF\xD8", &six], None, None),
        ("EOI after EXIF", vec![&six, b"\xFF\xD9"], Some(6), Some(6)),
        (
            "progressive, more scans after",
            vec![&six, &dqt, &sof2, &dht, &scan_data, &scan_data],
            Some(6),
            Some(6),
        ),
        (
            "between progressive scans",
            vec![&dqt, &sof2, &dht, &scan_data, &six, &scan_data],
            Some(6),
            None,
        ),
        (
            "ahead of EOI",
            vec![&dqt, &sof, &dht, &scan_data, &six],
            Some(6),
            None,
        ),
    ];
    for (name, pieces, main, now) in cases {
        let mut bytes = vec![0xFF, 0xD8];
        pieces
            .iter()
            .for_each(|piece| bytes.extend_from_slice(piece));
        // Every file closes on a scan and the end of the image.
        bytes.extend_from_slice(&scan_data);
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        assert_eq!(
            orientation_read_whole(&bytes),
            main,
            "{name}: main's reader"
        );
        assert_eq!(exif_orientation(&bytes), now, "{name}");
        // Cut anywhere, the file reads no orientation, or the one
        // it reads whole, and the walk never reads past the end.
        for cut in 0..bytes.len() {
            let read = exif_orientation(&bytes[..cut]);
            assert!(
                read.is_none() || read == now,
                "{name}, cut at {cut}: {read:?}"
            );
        }
    }
    // A segment whose length runs past the end of the file.
    let mut past = vec![0xFF, 0xD8, 0xFF, 0xE1, 0xFF, 0xF0];
    past.extend_from_slice(b"Exif\0\0");
    past.extend_from_slice(&orientation_tiff(true, 6));
    assert_eq!(exif_orientation(&past), None);
    assert_eq!(orientation_read_whole(&past), None);
}
