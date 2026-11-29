//! Recovery fixtures use literal offsets from the QCOW2 wire format.

use std::io::{self, Write};
use std::sync::Arc;

use flate2::{write::DeflateEncoder, Compression};
use fs_core::layers::conformance::salvage::{run, Damaged, Driver, Evidence};
use fs_core::layers::{DamageKind, Extent, SalvageError};
use fs_core::{BlockDevice, BlockRead};
use img_qcow2::{salvage::Qcow2Salvage, Qcow2Reader};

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

fn put32(image: &mut [u8], offset: usize, value: u32) {
    image[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

fn put64(image: &mut [u8], offset: usize, value: u64) {
    image[offset..offset + 8].copy_from_slice(&value.to_be_bytes());
}

fn healthy() -> Vec<u8> {
    let mut image = vec![0; REFCOUNTS + CLUSTER];
    image[..4].copy_from_slice(b"QFI\xfb");
    put32(&mut image, 4, 3);
    put32(&mut image, 20, 9);
    put64(&mut image, 24, VIRTUAL as u64);
    put32(&mut image, 36, 2);
    put64(&mut image, 40, L1 as u64);
    put64(&mut image, 48, REFCOUNTS as u64);
    put32(&mut image, 56, 1);
    put32(&mut image, 96, 4);
    put32(&mut image, 100, 104);
    put64(&mut image, L1, L2_A as u64);
    put64(&mut image, L1 + 8, L2_B as u64);
    put64(&mut image, L2_A, DATA_A as u64);
    put64(&mut image, L2_A + 16, DATA_B as u64);
    put64(&mut image, L2_B, DATA_C as u64);
    put64(&mut image, L2_B + 8, 1); // explicit zero
    image[DATA_A..DATA_A + CLUSTER].fill(0x71);
    image[DATA_B..DATA_B + CLUSTER].fill(0x82);
    image[DATA_C..DATA_C + CLUSTER].fill(0x93);
    image
}

fn expected() -> Vec<u8> {
    let mut guest = vec![0; VIRTUAL];
    guest[..CLUSTER].fill(0x71);
    guest[2 * CLUSTER..3 * CLUSTER].fill(0x82);
    guest[L1_SPAN..L1_SPAN + CLUSTER].fill(0x93);
    guest
}

struct Image {
    bytes: Vec<u8>,
    unreadable: Vec<Extent>,
}

impl Image {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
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
        let bytes = span
            .end()
            .filter(|&end| end <= self.size_bytes())
            .map(|end| &self.bytes[offset as usize..end as usize])
            .ok_or(fs_core::Error::OutOfBounds {
                offset,
                len: span.length,
                size: self.size_bytes(),
            })?;
        output.copy_from_slice(bytes);
        Ok(())
    }

    fn size_bytes(&self) -> u64 {
        self.bytes.len() as u64
    }
}

impl BlockDevice for Image {
    fn write_at(&self, _: u64, _: &[u8]) -> fs_core::Result<()> {
        Err(fs_core::Error::ReadOnly)
    }

    fn flush(&self) -> fs_core::Result<()> {
        Ok(())
    }

    fn is_writable(&self) -> bool {
        false
    }
}

struct Qcow2;

impl Driver for Qcow2 {
    type Adapter = Qcow2Salvage;
    type StrictError = String;

    fn salvage(&self, _: &dyn BlockRead) -> Qcow2Salvage {
        Qcow2Salvage
    }

    fn strict(&self, source: &dyn BlockRead) -> Result<(), String> {
        let mut bytes = vec![0; source.size_bytes() as usize];
        source
            .read_at(0, &mut bytes)
            .map_err(|err| err.to_string())?;
        let reader = Qcow2Reader::open_on_device(Arc::new(Image::new(bytes)))
            .map_err(|err| err.to_string())?;
        let mut guest = vec![0; reader.virtual_size() as usize];
        reader.read_at(0, &mut guest).map_err(|err| err.to_string())
    }

    fn healthy(&self) -> Vec<u8> {
        healthy()
    }

    fn damaged(&self) -> Vec<Damaged> {
        let mut reserved = healthy();
        put64(&mut reserved, L2_A + 8, 2);
        let mut bad_signature = healthy();
        bad_signature[0] ^= 1;
        let mut bad_refcount_pointer = healthy();
        put64(&mut bad_refcount_pointer, 48, REFCOUNTS as u64 + 1);
        let mut bad_l1 = healthy();
        put64(&mut bad_l1, L1, 0x10000);
        let mut short_l1 = healthy();
        put32(&mut short_l1, 36, 1);
        vec![
            Damaged::new("L2 reserved bit", reserved, Evidence::BrokenWalk),
            Damaged::new(
                "bad header magic",
                bad_signature,
                Evidence::Damage(DamageKind::Signature),
            ),
            Damaged::new(
                "bad refcount table pointer",
                bad_refcount_pointer,
                Evidence::Damage(DamageKind::Malformed),
            ),
            Damaged::new("L2 table outside the file", bad_l1, Evidence::BrokenWalk),
            Damaged::new(
                "undersized L1",
                short_l1,
                Evidence::Damage(DamageKind::Malformed),
            ),
            Damaged::new(
                "unreadable L1 entry",
                healthy(),
                Evidence::Damage(DamageKind::Unreadable),
            )
            .unreadable(Extent::new(L1 as u64, 8)),
            Damaged::new(
                "unreadable L2 entry",
                healthy(),
                Evidence::Damage(DamageKind::Unreadable),
            )
            .unreadable(Extent::new(L2_A as u64 + 8, 8)),
        ]
    }
}

#[test]
fn the_salvage_adapter_conforms() {
    run(&Qcow2).assert_conforms();
}

/// Compare every surviving byte, including the sparse regions, and check
/// that any read crossing an unknown run leaves the caller's buffer alone.
fn check(image: &Image, unknown: &[Extent]) {
    let disk = Qcow2Salvage.virtual_disk(image).unwrap();
    assert_eq!(disk.size_bytes(), VIRTUAL as u64);
    assert_eq!(disk.unknown(), unknown);
    let expected = expected();
    let mut at = 0;
    for span in unknown {
        let mut known = vec![0xFF; span.offset as usize - at];
        disk.read_at(at as u64, &mut known).unwrap();
        assert_eq!(known[..], expected[at..span.offset as usize]);

        let crossing = span.offset.saturating_sub(1);
        let mut refused = [0xAA; 2];
        assert!(disk.read_at(crossing, &mut refused).is_err());
        assert_eq!(refused, [0xAA; 2]);
        at = span.end().unwrap() as usize;
    }
    let mut tail = vec![0xFF; VIRTUAL - at];
    disk.read_at(at as u64, &mut tail).unwrap();
    assert_eq!(tail[..], expected[at..]);
}

#[test]
fn ancillary_header_damage_leaves_the_active_map_readable() {
    let mut bytes = healthy();
    put64(&mut bytes, 48, REFCOUNTS as u64 + 1);
    put64(&mut bytes, 72, 2); // corrupt bit is recorded evidence
    check(&Image::new(bytes), &[]);
}

#[test]
fn unreadable_table_entries_leave_their_neighbors_intact() {
    let mut image = Image::new(healthy());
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
    let mut bytes = healthy();
    // Move L2 B after all data and cut the image after one full entry and
    // half of the next one. Zero in that partial entry proves nothing.
    let tail = bytes.len();
    bytes.extend_from_slice(&(DATA_C as u64).to_be_bytes());
    bytes.extend_from_slice(&[0; 4]);
    put64(&mut bytes, L1 + 8, tail as u64);
    check(
        &Image::new(bytes),
        &[Extent::new(
            (L1_SPAN + CLUSTER) as u64,
            (3 * CLUSTER) as u64,
        )],
    );
}

#[test]
fn a_truncated_data_cluster_keeps_its_readable_prefix() {
    let mut bytes = healthy();
    bytes.truncate(DATA_C + 100);
    check(
        &Image::new(bytes),
        &[Extent::new((L1_SPAN + 100) as u64, (CLUSTER - 100) as u64)],
    );
}

#[test]
fn a_data_pointer_into_an_l2_table_is_unknown() {
    let mut bytes = healthy();
    put64(&mut bytes, L2_A, L2_B as u64);
    check(&Image::new(bytes), &[Extent::new(0, CLUSTER as u64)]);
}

#[test]
fn compressed_data_is_read_or_marked_unknown() {
    let mut bytes = healthy();
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&[0x71; CLUSTER]).unwrap();
    let compressed = encoder.finish().unwrap();
    bytes[DATA_A..DATA_A + compressed.len()].copy_from_slice(&compressed);
    put64(&mut bytes, L2_A, (1 << 62) | DATA_A as u64);
    check(&Image::new(bytes.clone()), &[]);
    bytes[DATA_A] = 0x07; // deflate block type 3 is reserved
    check(&Image::new(bytes), &[Extent::new(0, CLUSTER as u64)]);
}

#[test]
fn explicit_zero_survives_without_the_backing_file() {
    let mut bytes = healthy();
    put64(&mut bytes, 8, 112);
    put32(&mut bytes, 16, 4);
    bytes[112..116].copy_from_slice(b"base");
    let image = Image::new(bytes);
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
    let mut bytes = healthy();
    bytes[0] ^= 1;
    assert!(matches!(
        Qcow2Salvage.virtual_disk(&Image::new(bytes)),
        Err(SalvageError::NoGeometry)
    ));
}

#[test]
fn version_two_and_an_unreadable_data_sector() {
    let mut bytes = healthy();
    put32(&mut bytes, 4, 2);
    put64(&mut bytes, L2_B + 8, 0); // v2 has no explicit zero flag
    let mut image = Image::new(bytes);
    check(&image, &[]);
    image
        .unreadable
        .push(Extent::new(DATA_B as u64, CLUSTER as u64));
    check(&image, &[Extent::new((2 * CLUSTER) as u64, CLUSTER as u64)]);
}

#[test]
fn an_undersized_l1_marks_the_uncovered_guest_tail() {
    let mut bytes = healthy();
    put32(&mut bytes, 36, 1);
    check(
        &Image::new(bytes),
        &[Extent::new(L1_SPAN as u64, (VIRTUAL - L1_SPAN) as u64)],
    );
}
