//! Recovery fixtures use literal offsets from the QCOW2 wire format.
//!
//! Every fixture is an image file on disk (a `FileVolume`), never bytes held
//! in memory: a damaged case is either the file itself, written to, or an
//! `Overlay` of its few damaged bytes over the healthy file.

use std::io::{self, Write};
use std::sync::Arc;

use flate2::{write::DeflateEncoder, Compression};
use fs_core::layers::conformance::salvage::{
    run_sources, DamagedSource, Evidence, Overlay, SourceDriver,
};
use fs_core::layers::{DamageKind, Extent, SalvageError};
use fs_core::test_support::{FileVolume, ImageDevice};
use fs_core::{BlockDevice, BlockRead, ReadOnlyDevice};
use img_qcow2::{salvage::Qcow2Salvage, Qcow2Reader};

/// How much of the guest one read asks for when the whole of it is checked.
const CHUNK: usize = 64 * 1024;
const CLUSTER: usize = 512;
const L1_SPAN: usize = 64 * CLUSTER;
const VIRTUAL: usize = L1_SPAN + 4 * CLUSTER;
const L1: usize = CLUSTER;
const L2_A: usize = 2 * CLUSTER;
const L2_B: usize = 3 * CLUSTER;
const DATA_A: usize = 4 * CLUSTER;
const DATA_B: usize = 5 * CLUSTER;
const DATA_C: usize = 6 * CLUSTER;
const REFCOUNTS: usize = 7 * CLUSTER;
/// The healthy image's length: it ends with the refcount block.
const IMAGE: usize = REFCOUNTS + CLUSTER;

/// A fixture image in a sparse file of its own, beside the test executable
/// (a disk-backed directory, never tmpfs), removed when the last handle on it
/// closes.
struct Fixture {
    volume: FileVolume,
    writer: ImageDevice,
    len: u64,
}

impl Fixture {
    /// The healthy image.
    fn healthy() -> Self {
        Self::healthy_in(IMAGE as u64)
    }

    /// The healthy image in a file of `len` bytes: cut short when `len` is
    /// below [`IMAGE`], with zeros after it when above.
    fn healthy_in(len: u64) -> Self {
        let root = std::env::current_exe()
            .expect("locate the test executable")
            .parent()
            .expect("the test executable has a parent directory")
            .to_owned();
        let volume = FileVolume::new_sparse(&root, len).expect("create the fixture image");
        let writer = volume
            .open_device()
            .expect("open the fixture image to write");
        let fixture = Fixture {
            volume,
            writer,
            len,
        };
        fixture.put(0, b"QFI\xfb");
        fixture.put32(4, 3);
        fixture.put32(20, 9);
        fixture.put64(24, VIRTUAL as u64);
        fixture.put32(36, 2);
        fixture.put64(40, L1 as u64);
        fixture.put64(48, REFCOUNTS as u64);
        fixture.put32(56, 1);
        fixture.put32(96, 4);
        fixture.put32(100, 104);
        fixture.put64(L1, L2_A as u64);
        fixture.put64(L1 + 8, L2_B as u64);
        fixture.put64(L2_A, DATA_A as u64);
        fixture.put64(L2_A + 16, DATA_B as u64);
        fixture.put64(L2_B, DATA_C as u64);
        fixture.put64(L2_B + 8, 1); // explicit zero
        fixture.put(DATA_A, &[0x71; CLUSTER]);
        fixture.put(DATA_B, &[0x82; CLUSTER]);
        fixture.put(DATA_C, &[0x93; CLUSTER]);
        fixture
    }

    /// Writes `bytes` at `offset`, keeping only what falls inside the file,
    /// so the same writes build a whole image and one cut short.
    fn put(&self, offset: usize, bytes: &[u8]) {
        let len = self.len as usize;
        let end = (offset + bytes.len()).min(len);
        if offset < end {
            self.writer
                .write_at(offset as u64, &bytes[..end - offset])
                .expect("write the fixture image");
        }
    }

    fn put32(&self, offset: usize, value: u32) {
        self.put(offset, &value.to_be_bytes());
    }

    fn put64(&self, offset: usize, value: u64) {
        self.put(offset, &value.to_be_bytes());
    }

    /// The file, read through a handle of its own.
    fn read_only(&self) -> Arc<dyn BlockRead> {
        Arc::new(
            self.volume
                .open_read()
                .expect("open the fixture image to read"),
        )
    }

    /// The file as a source, with nothing unreadable yet.
    fn image(&self) -> Image {
        Image::new(self.read_only())
    }
}

/// What the healthy image's guest holds at `at`.
fn expected_at(at: usize) -> u8 {
    if at < CLUSTER {
        0x71
    } else if (2 * CLUSTER..3 * CLUSTER).contains(&at) {
        0x82
    } else if (L1_SPAN..L1_SPAN + CLUSTER).contains(&at) {
        0x93
    } else {
        0
    }
}

/// What the healthy image's guest holds over `range`.
fn expected(range: std::ops::Range<usize>) -> Vec<u8> {
    range.map(expected_at).collect()
}

/// A fixture file whose reads fail wherever they touch an unreadable extent,
/// as on failing media.
struct Image {
    source: Arc<dyn BlockRead>,
    unreadable: Vec<Extent>,
}

impl Image {
    fn new(source: Arc<dyn BlockRead>) -> Self {
        Self {
            source,
            unreadable: Vec::new(),
        }
    }
}

impl BlockRead for Image {
    fn read_at(&self, offset: u64, output: &mut [u8]) -> fs_core::Result<()> {
        let span = Extent::new(offset, output.len() as u64);
        if self
            .unreadable
            .iter()
            .any(|bad| offset < bad.end().unwrap() && bad.offset < span.end().unwrap_or(u64::MAX))
        {
            return Err(io::Error::other("unreadable fixture bytes").into());
        }
        span.end()
            .filter(|&end| end <= self.size_bytes())
            .ok_or(fs_core::Error::OutOfBounds {
                offset,
                len: span.length,
                size: self.size_bytes(),
            })?;
        self.source.read_at(offset, output)
    }

    fn size_bytes(&self) -> u64 {
        self.source.size_bytes()
    }
}

struct Qcow2 {
    healthy: Fixture,
}

impl SourceDriver for Qcow2 {
    type Adapter = Qcow2Salvage;
    type StrictError = String;

    fn salvage(&self, _: &dyn BlockRead) -> Qcow2Salvage {
        Qcow2Salvage
    }

    /// Opens the source and reads the whole guest, a mebibyte at a time.
    fn strict(&self, source: Arc<dyn BlockRead>) -> Result<(), String> {
        let reader = Qcow2Reader::open_on_device(Arc::new(ReadOnlyDevice::new(source)))
            .map_err(|err| err.to_string())?;
        let size = reader.virtual_size();
        let mut guest = vec![0; CHUNK];
        let mut at = 0;
        while at < size {
            let want = CHUNK.min((size - at) as usize);
            reader
                .read_at(at, &mut guest[..want])
                .map_err(|err| err.to_string())?;
            at += want as u64;
        }
        Ok(())
    }

    fn healthy(&self) -> Arc<dyn BlockRead> {
        self.healthy.read_only()
    }

    fn damaged(&self, healthy: &Arc<dyn BlockRead>) -> Vec<DamagedSource> {
        let patched = |offset: usize, bytes: &[u8]| -> Arc<dyn BlockRead> {
            Arc::new(Overlay::new(healthy.clone()).patch(offset as u64, bytes))
        };
        vec![
            DamagedSource::new(
                "L2 reserved bit",
                patched(L2_A + 8, &2u64.to_be_bytes()),
                Evidence::BrokenWalk,
            ),
            DamagedSource::new(
                "bad header magic",
                patched(0, &[b'Q' ^ 1]),
                Evidence::Damage(DamageKind::Signature),
            ),
            DamagedSource::new(
                "bad refcount table pointer",
                patched(48, &(REFCOUNTS as u64 + 1).to_be_bytes()),
                Evidence::Damage(DamageKind::Malformed),
            ),
            DamagedSource::new(
                "L2 table outside the file",
                patched(L1, &0x10000u64.to_be_bytes()),
                Evidence::BrokenWalk,
            ),
            DamagedSource::new(
                "undersized L1",
                patched(36, &1u32.to_be_bytes()),
                Evidence::Damage(DamageKind::Malformed),
            ),
            DamagedSource::new(
                "unreadable L1 entry",
                healthy.clone(),
                Evidence::Damage(DamageKind::Unreadable),
            )
            .unreadable(Extent::new(L1 as u64, 8)),
            DamagedSource::new(
                "unreadable L2 entry",
                healthy.clone(),
                Evidence::Damage(DamageKind::Unreadable),
            )
            .unreadable(Extent::new(L2_A as u64 + 8, 8)),
        ]
    }
}

#[test]
fn the_salvage_adapter_conforms() {
    run_sources(&Qcow2 {
        healthy: Fixture::healthy(),
    })
    .assert_conforms();
}

/// Compare every surviving byte, including the sparse regions, and check
/// that any read crossing an unknown run leaves the caller's buffer alone.
fn check(image: &Image, unknown: &[Extent]) {
    let disk = Qcow2Salvage.virtual_disk(image).unwrap();
    assert_eq!(disk.size_bytes(), VIRTUAL as u64);
    assert_eq!(disk.unknown(), unknown);
    let mut at = 0;
    for span in unknown {
        let mut known = vec![0xFF; span.offset as usize - at];
        disk.read_at(at as u64, &mut known).unwrap();
        assert_eq!(known[..], expected(at..span.offset as usize)[..]);

        let crossing = span.offset.saturating_sub(1);
        let mut refused = [0xAA; 2];
        assert!(disk.read_at(crossing, &mut refused).is_err());
        assert_eq!(refused, [0xAA; 2]);
        at = span.end().unwrap() as usize;
    }
    let mut tail = vec![0xFF; VIRTUAL - at];
    disk.read_at(at as u64, &mut tail).unwrap();
    assert_eq!(tail[..], expected(at..VIRTUAL)[..]);
}

#[test]
fn ancillary_header_damage_leaves_the_active_map_readable() {
    let fixture = Fixture::healthy();
    fixture.put64(48, REFCOUNTS as u64 + 1);
    fixture.put64(72, 2); // corrupt bit is recorded evidence
    check(&fixture.image(), &[]);
}

#[test]
fn unreadable_table_entries_leave_their_neighbors_intact() {
    let fixture = Fixture::healthy();
    let mut image = fixture.image();
    image.unreadable.push(Extent::new(L2_A as u64 + 8, 8));
    check(&image, &[Extent::new(CLUSTER as u64, CLUSTER as u64)]);
    image.unreadable.push(Extent::new(L1 as u64 + 8, 8));
    check(
        &image,
        &[
            Extent::new(CLUSTER as u64, CLUSTER as u64),
            Extent::new(L1_SPAN as u64, (VIRTUAL - L1_SPAN) as u64),
        ],
    );
}

#[test]
fn a_truncated_l2_table_keeps_its_complete_entries() {
    // Move L2 B after all data and cut the image after one full entry and
    // half of the next one. Zero in that partial entry proves nothing.
    let tail = IMAGE;
    let fixture = Fixture::healthy_in((tail + 8 + 4) as u64);
    fixture.put64(tail, DATA_C as u64);
    fixture.put64(L1 + 8, tail as u64);
    check(
        &fixture.image(),
        &[Extent::new(
            (L1_SPAN + CLUSTER) as u64,
            (3 * CLUSTER) as u64,
        )],
    );
}

#[test]
fn a_truncated_data_cluster_keeps_its_readable_prefix() {
    let fixture = Fixture::healthy_in((DATA_C + 100) as u64);
    check(
        &fixture.image(),
        &[Extent::new((L1_SPAN + 100) as u64, (CLUSTER - 100) as u64)],
    );
}

#[test]
fn a_data_pointer_into_an_l2_table_is_unknown() {
    let fixture = Fixture::healthy();
    fixture.put64(L2_A, L2_B as u64);
    check(&fixture.image(), &[Extent::new(0, CLUSTER as u64)]);
}

#[test]
fn compressed_data_is_read_or_marked_unknown() {
    let fixture = Fixture::healthy();
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&[0x71; CLUSTER]).unwrap();
    let compressed = encoder.finish().unwrap();
    fixture.put(DATA_A, &compressed);
    fixture.put64(L2_A, (1 << 62) | DATA_A as u64);
    check(&fixture.image(), &[]);
    fixture.put(DATA_A, &[0x07]); // deflate block type 3 is reserved
    check(&fixture.image(), &[Extent::new(0, CLUSTER as u64)]);
}

#[test]
fn explicit_zero_survives_without_the_backing_file() {
    let fixture = Fixture::healthy();
    fixture.put64(8, 112);
    fixture.put32(16, 4);
    fixture.put(112, b"base");
    let image = fixture.image();
    let disk = Qcow2Salvage.virtual_disk(&image).unwrap();
    let mut data = [0xFF; CLUSTER];
    disk.read_at((L1_SPAN + CLUSTER) as u64, &mut data).unwrap();
    assert_eq!(data, [0; CLUSTER]);
    assert!(disk.read_at(CLUSTER as u64, &mut data).is_err());
    assert!(disk
        .unknown()
        .contains(&Extent::new(CLUSTER as u64, CLUSTER as u64)));
}

#[test]
fn the_active_header_cannot_be_replaced_by_a_guess() {
    let fixture = Fixture::healthy();
    fixture.put(0, &[b'Q' ^ 1]);
    assert!(matches!(
        Qcow2Salvage.virtual_disk(&fixture.image()),
        Err(SalvageError::NoGeometry)
    ));
}

#[test]
fn version_two_and_an_unreadable_data_sector() {
    let fixture = Fixture::healthy();
    fixture.put32(4, 2);
    fixture.put64(L2_B + 8, 0); // v2 has no explicit zero flag
    let mut image = fixture.image();
    check(&image, &[]);
    image
        .unreadable
        .push(Extent::new(DATA_B as u64, CLUSTER as u64));
    check(&image, &[Extent::new((2 * CLUSTER) as u64, CLUSTER as u64)]);
}

#[test]
fn an_undersized_l1_marks_the_uncovered_guest_tail() {
    let fixture = Fixture::healthy();
    fixture.put32(36, 1);
    check(
        &fixture.image(),
        &[Extent::new(L1_SPAN as u64, (VIRTUAL - L1_SPAN) as u64)],
    );
}
