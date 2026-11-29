//! Read-only recovery of the active QCOW2 virtual disk.
//!
//! QCOW2 has a single header and no redundant active L1 or L2 tables.
//! Internal snapshots describe older disks. A table entry can be recovered
//! only when its bytes and the geometry needed to interpret it survive.

use std::collections::BTreeMap;
use std::io;
use std::ops::ControlFlow;

use fs_core::layers::{
    Candidate, CandidateKind, CandidateState, Capabilities, Damage, DamageKind, DamageReport,
    Encoding, Extent, ExtentWalk, Feature, Integrity, Parent, ParentClaim, SalvageAdapter,
    SalvageError, ScanReport, Severity, Sink, Tree, TreeNode, WalkEnd, WalkExtent,
};
use fs_core::BlockRead;
use serde::{Deserialize, Serialize};

use crate::header::{offsets, Header, QCOW2_MAGIC};
use crate::reader::{
    decode_cluster, decode_compressed_descriptor, L1_RESERVED_MASK, L2_FLAG_COMPRESSED,
    L2_FLAG_COPIED, L2_FLAG_ZERO, L2_RESERVED_MASK, OFFSET_MASK, TABLE_ENTRY_BYTES as ENTRY,
};
use crate::Error;

// QEMU limits the active L1 table to 32 MiB.
const MAX_L1_BYTES: u64 = 32 * 1024 * 1024;
const BUFFER: usize = 4096;
const SECTOR: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "kebab-case")]
pub enum Qcow2Detail {
    Header,
    L1 { entry: u64 },
    L2 { entry: u64 },
}

/// Salvage operations for the active image on the supplied source.
#[derive(Clone, Copy, Debug, Default)]
pub struct Qcow2Salvage;

struct Layout {
    header: Header,
    record: Extent,
    l1: Extent,
    metadata: Vec<Extent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Storage {
    Unknown,
    Zero,
    Plain(u64),
    Compressed(Extent),
}

fn overlaps(one: Extent, other: Extent) -> bool {
    one.length != 0
        && other.length != 0
        && one.offset < other.offset.saturating_add(other.length)
        && other.offset < one.offset.saturating_add(one.length)
}

fn damage(kind: DamageKind, location: Extent, structure: &str, detail: impl ToString) -> Damage {
    Damage {
        kind,
        severity: Severity::Error,
        location,
        structure: structure.into(),
        detail: detail.to_string(),
    }
}

/// Read only the fields present in this version. A failure in the extension
/// area must not hide a readable v2 header or v3 base header.
fn header(source: &dyn BlockRead) -> Result<(Header, Extent), Damage> {
    let mut bytes = [0; offsets::COMPRESSION_TYPE + 1];
    let base = offsets::v2_implicit::HEADER_LENGTH as usize;
    read_header_tail(source, &mut bytes, 0, base).map_err(|mut finding| {
        if finding.kind == DamageKind::Unreadable {
            // An unreadable version leaves the length of this record unknown.
            finding.location.length = (bytes.len() as u64).min(source.size_bytes());
        }
        finding
    })?;
    if u32::from_be_bytes(bytes[..4].try_into().unwrap()) != QCOW2_MAGIC {
        return Err(damage(
            DamageKind::Signature,
            Extent::new(0, 4),
            "header",
            Error::NotQcow2,
        ));
    }
    let version_at = offsets::VERSION;
    let version = u32::from_be_bytes(bytes[version_at..version_at + 4].try_into().unwrap());
    let mut len = base;
    if version == 3 {
        len = offsets::V3_BASE_HEADER_LENGTH as usize;
        read_header_tail(source, &mut bytes, base, len)?;
        let length_at = offsets::HEADER_LENGTH;
        let header_len = u32::from_be_bytes(bytes[length_at..length_at + 4].try_into().unwrap());
        if header_len > offsets::V3_BASE_HEADER_LENGTH {
            read_header_tail(source, &mut bytes, len, len + 1)?;
            len += 1;
        }
    }
    let record = Extent::new(0, len as u64);
    Header::parse_fields(&bytes[..len])
        .map(|header| (header, record))
        .map_err(|err| damage(DamageKind::Malformed, record, "header", err))
}

fn read_header_tail(
    source: &dyn BlockRead,
    bytes: &mut [u8],
    start: usize,
    end: usize,
) -> Result<(), Damage> {
    if end as u64 > source.size_bytes() {
        return Err(damage(
            DamageKind::Missing,
            Extent::new(0, end as u64),
            "header",
            "header ends before its required fields",
        ));
    }
    source
        .read_at(start as u64, &mut bytes[start..end])
        .map_err(|err| {
            damage(
                DamageKind::Unreadable,
                Extent::new(0, end as u64),
                "header",
                err,
            )
        })
}

impl Layout {
    fn new((header, record): (Header, Extent)) -> Result<Self, Damage> {
        header
            .check_supported()
            .map_err(|err| damage(DamageKind::Malformed, record, "header", err))?;
        let cluster = header.cluster_size;
        let l1 = Extent::new(header.l1_table_offset, u64::from(header.l1_size) * ENTRY);
        let header_length = u64::from(header.header_length);
        let l1_storage = l1.length.div_ceil(cluster) * cluster;
        if header_length < u64::from(offsets::v2_implicit::HEADER_LENGTH)
            || (header.version == 3 && header_length < u64::from(offsets::V3_BASE_HEADER_LENGTH))
            || header_length > cluster
            || l1.length > MAX_L1_BYTES
            || (l1.length > 0
                && (l1.offset < cluster
                    || !l1.offset.is_multiple_of(cluster)
                    || l1.offset.checked_add(l1_storage).is_none()))
        {
            return Err(damage(
                DamageKind::Malformed,
                record,
                "header",
                "invalid active L1 or header geometry",
            ));
        }

        let mut metadata = vec![Extent::new(0, cluster), Extent::new(l1.offset, l1_storage)];
        // Ancillary tables are unnecessary to follow the active map. Keep
        // plausible ranges as metadata even if their recorded ends are lost.
        let refcounts = Extent::new(
            header.refcount_table_offset,
            u64::from(header.refcount_table_clusters) * cluster,
        );
        let snapshots = Extent::new(header.snapshots_offset, cluster);
        for (extent, present) in [
            (refcounts, refcounts.length > 0),
            (snapshots, header.nb_snapshots > 0),
        ] {
            if present
                && extent.offset >= cluster
                && extent.offset.is_multiple_of(cluster)
                && extent.end().is_some()
            {
                metadata.push(extent);
            }
        }
        if metadata
            .iter()
            .skip(2)
            .any(|&other| overlaps(metadata[1], other))
        {
            return Err(damage(
                DamageKind::Mismatch,
                record,
                "header",
                "active L1 overlaps another metadata table",
            ));
        }
        Ok(Self {
            header,
            record,
            l1,
            metadata,
        })
    }

    fn hole(&self) -> Storage {
        if self.header.backing_file_offset != 0 && self.header.backing_file_size != 0 {
            Storage::Unknown
        } else {
            Storage::Zero
        }
    }

    fn l1_target(&self, raw: u64) -> Result<Option<u64>, &'static str> {
        if raw == 0 {
            return Ok(None);
        }
        let offset = raw & OFFSET_MASK;
        let cluster = self.header.cluster_size;
        if raw & L1_RESERVED_MASK != 0 || offset == 0 || !offset.is_multiple_of(cluster) {
            return Err("invalid L2 table pointer");
        }
        let table = Extent::new(offset, cluster);
        if self.metadata.iter().any(|&extent| overlaps(extent, table)) {
            return Err("L2 table enters another metadata table");
        }
        Ok(Some(offset))
    }

    fn l2_storage(
        &self,
        raw: u64,
        tables: &BTreeMap<u64, Extent>,
    ) -> Result<Storage, &'static str> {
        let cluster = self.header.cluster_size;
        let storage = if raw & L2_FLAG_COMPRESSED != 0 {
            if raw & L2_FLAG_COPIED != 0 {
                return Err("compressed entry has the copied bit set");
            }
            let (offset, length) = decode_compressed_descriptor(raw, self.header.cluster_bits);
            Storage::Compressed(Extent::new(offset, length as u64))
        } else {
            let v2_reserved = if self.header.version == 2 {
                L2_FLAG_ZERO
            } else {
                0
            };
            if raw & (L2_RESERVED_MASK | v2_reserved) != 0 {
                return Err("L2 entry has reserved bits set");
            }
            let offset = raw & OFFSET_MASK;
            if !offset.is_multiple_of(cluster) {
                return Err("unaligned data cluster pointer");
            }
            if raw & L2_FLAG_ZERO != 0 {
                return Ok(Storage::Zero);
            }
            if raw == 0 {
                return Ok(self.hole());
            }
            if offset == 0 {
                return Err("invalid data cluster pointer");
            }
            Storage::Plain(offset)
        };
        let extent = match storage {
            Storage::Plain(offset) => Extent::new(offset, cluster),
            Storage::Compressed(extent) => extent,
            _ => unreachable!(),
        };
        let first = extent.offset / cluster * cluster;
        let end = extent.offset + extent.length;
        if self
            .metadata
            .iter()
            .any(|&metadata| overlaps(metadata, extent))
            || tables.range(first..end).next().is_some()
        {
            return Err("data enters a metadata table");
        }
        Ok(storage)
    }

    fn entry_span(&self) -> u64 {
        self.header.cluster_size * self.header.l2_entries()
    }

    fn codec(&self) -> &'static str {
        if self.header.compression_type == 1 {
            "zstd"
        } else {
            "deflate"
        }
    }
}

struct Index {
    l1: Vec<Option<u64>>,
    tables: BTreeMap<u64, Extent>,
}

impl Index {
    fn new(source: &dyn BlockRead, layout: &Layout) -> Self {
        let mut index = Self {
            l1: Vec::new(),
            tables: BTreeMap::new(),
        };
        let _ = visit_entries(source, layout.l1, |_, raw| {
            index.l1.push(raw);
            if let Some(target) = raw.and_then(|raw| layout.l1_target(raw).ok().flatten()) {
                if target < source.size_bytes() {
                    index
                        .tables
                        .insert(target, Extent::new(target, layout.header.cluster_size));
                }
            }
            ControlFlow::Continue(())
        });
        index
    }
}

/// Scan complete records inside the source. Retry failed reads in progressively
/// smaller pieces to keep a bad entry from hiding any of its neighbors.
fn visit_entries(
    source: &dyn BlockRead,
    table: Extent,
    mut visit: impl FnMut(Extent, Option<u64>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let length = table
        .length
        .min(source.size_bytes().saturating_sub(table.offset));
    let length = length / ENTRY * ENTRY;
    let mut bytes = [0; BUFFER];
    let mut done = 0;
    while done < length {
        let count = (length - done).min(BUFFER as u64) as usize;
        visit_readable(
            source,
            table.offset + done,
            &mut bytes[..count],
            ENTRY as usize,
            &mut |offset, bytes, length| {
                if let Some(bytes) = bytes {
                    for (index, chunk) in bytes.chunks_exact(ENTRY as usize).enumerate() {
                        visit(
                            Extent::new(offset + index as u64 * ENTRY, ENTRY),
                            Some(u64::from_be_bytes(chunk.try_into().unwrap())),
                        )?;
                    }
                    ControlFlow::Continue(())
                } else {
                    visit(Extent::new(offset, length as u64), None)
                }
            },
        )?;
        done += count as u64;
    }
    ControlFlow::Continue(())
}

fn visit_readable(
    source: &dyn BlockRead,
    offset: u64,
    bytes: &mut [u8],
    unit: usize,
    visit: &mut impl FnMut(u64, Option<&[u8]>, usize) -> ControlFlow<()>,
) -> ControlFlow<()> {
    if source.read_at(offset, bytes).is_ok() {
        visit(offset, Some(bytes), bytes.len())
    } else if bytes.len() <= unit {
        visit(offset, None, bytes.len())
    } else {
        let mid = (bytes.len() / 2 / unit).max(1) * unit;
        let (left, right) = bytes.split_at_mut(mid);
        visit_readable(source, offset, left, unit, visit)?;
        visit_readable(source, offset + mid as u64, right, unit, visit)
    }
}

fn visit_payload(
    source: &dyn BlockRead,
    stored: Extent,
    buffer: &mut [u8; BUFFER],
    unit: usize,
    mut visit: impl FnMut(u64, Option<&[u8]>, usize) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut done = 0;
    while done < stored.length {
        let count = (stored.length - done).min(BUFFER as u64) as usize;
        visit_readable(
            source,
            stored.offset + done,
            &mut buffer[..count],
            unit,
            &mut visit,
        )?;
        done += count as u64;
    }
    ControlFlow::Continue(())
}

fn decode(
    source: &dyn BlockRead,
    stored: Extent,
    cluster: usize,
    codec: u8,
) -> fs_core::Result<Vec<u8>> {
    let mut bytes = vec![0; stored.length as usize];
    source.read_at(stored.offset, &mut bytes)?;
    decode_cluster(&bytes, cluster, codec)
        .map_err(|err| fs_core::Error::Io(io::Error::new(io::ErrorKind::InvalidData, err)))
}

#[derive(Clone, Copy)]
struct Run {
    guest: Extent,
    storage: Storage,
}

/// Recovered read-only view of the active virtual disk.
pub struct VirtualDisk<'a> {
    source: &'a dyn BlockRead,
    size: u64,
    cluster: usize,
    codec: u8,
    runs: Vec<Run>,
    unknown: Vec<Extent>,
}

impl VirtualDisk<'_> {
    /// Guest ranges whose bytes could not be established during recovery.
    pub fn unknown(&self) -> &[Extent] {
        &self.unknown
    }

    fn push(&mut self, length: u64, storage: Storage) {
        if length == 0 {
            return;
        }
        let offset = self
            .runs
            .last()
            .map_or(0, |run| run.guest.offset + run.guest.length);
        let matches = |run: &Run| match (run.storage, storage) {
            (Storage::Unknown, Storage::Unknown) | (Storage::Zero, Storage::Zero) => true,
            (Storage::Plain(a), Storage::Plain(b)) => a + run.guest.length == b,
            _ => false,
        };
        if let Some(last) = self.runs.last_mut().filter(|run| matches(run)) {
            last.guest.length += length;
            if storage == Storage::Unknown {
                self.unknown.last_mut().unwrap().length += length;
            }
        } else {
            let guest = Extent::new(offset, length);
            self.runs.push(Run { guest, storage });
            if storage == Storage::Unknown {
                self.unknown.push(guest);
            }
        }
    }

    fn recover(&mut self, length: u64, storage: Storage, buffer: &mut [u8; BUFFER]) {
        match storage {
            Storage::Plain(offset) => {
                let source = self.source;
                let available = length.min(source.size_bytes().saturating_sub(offset));
                let _ = visit_payload(
                    source,
                    Extent::new(offset, available),
                    buffer,
                    SECTOR,
                    |at, bytes, length| {
                        self.push(
                            length as u64,
                            bytes.map_or(Storage::Unknown, |_| Storage::Plain(at)),
                        );
                        ControlFlow::Continue(())
                    },
                );
                self.push(length - available, Storage::Unknown);
            }
            Storage::Compressed(stored) => {
                let readable = stored
                    .end()
                    .is_some_and(|end| end <= self.source.size_bytes())
                    && decode(self.source, stored, self.cluster, self.codec).is_ok();
                self.push(length, if readable { storage } else { Storage::Unknown });
            }
            _ => self.push(length, storage),
        }
    }
}

impl BlockRead for VirtualDisk<'_> {
    fn size_bytes(&self) -> u64 {
        self.size
    }

    fn read_at(&self, offset: u64, mut output: &mut [u8]) -> fs_core::Result<()> {
        let request = Extent::new(offset, output.len() as u64);
        if request.end().is_none_or(|end| end > self.size) {
            return Err(fs_core::Error::OutOfBounds {
                offset,
                len: request.length,
                size: self.size,
            });
        }
        let first_unknown = self
            .unknown
            .partition_point(|span| span.offset + span.length <= offset);
        if self
            .unknown
            .get(first_unknown)
            .is_some_and(|&span| overlaps(span, request))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unrecovered QCOW2 guest range",
            )
            .into());
        }

        let first = self
            .runs
            .partition_point(|run| run.guest.offset + run.guest.length <= offset);
        let mut offset = offset;
        for run in &self.runs[first..] {
            if output.is_empty() {
                break;
            }
            let skip = offset - run.guest.offset;
            let count = (run.guest.length - skip).min(output.len() as u64) as usize;
            let (chunk, tail) = output.split_at_mut(count);
            match run.storage {
                Storage::Zero => chunk.fill(0),
                Storage::Plain(host) => self.source.read_at(host + skip, chunk)?,
                Storage::Compressed(stored) => {
                    let decoded = decode(self.source, stored, self.cluster, self.codec)?;
                    let skip = skip as usize;
                    chunk.copy_from_slice(&decoded[skip..skip + count]);
                }
                Storage::Unknown => unreachable!("unknown ranges were checked before reading"),
            }
            offset += count as u64;
            output = tail;
        }
        Ok(())
    }
}

impl Qcow2Salvage {
    /// Recover the active mapping and identify guest ranges that cannot be read.
    ///
    /// Backing files are not opened. Unallocated ranges of an image with a
    /// backing file are unknown, while explicit v3 zero entries remain zeros.
    pub fn virtual_disk<'a>(
        &self,
        source: &'a dyn BlockRead,
    ) -> Result<VirtualDisk<'a>, SalvageError> {
        let layout = header(source)
            .and_then(Layout::new)
            .map_err(|_| SalvageError::NoGeometry)?;
        let index = Index::new(source, &layout);
        let cluster = layout.header.cluster_size;
        let mut disk = VirtualDisk {
            source,
            size: layout.header.virtual_size,
            cluster: cluster as usize,
            codec: layout.header.compression_type,
            runs: Vec::new(),
            unknown: Vec::new(),
        };
        let mut buffer = [0; BUFFER];
        let mut left = disk.size;
        for raw in index.l1 {
            if left == 0 {
                break;
            }
            let length = left.min(layout.entry_span());
            let target = raw.and_then(|raw| layout.l1_target(raw).ok());
            match target {
                Some(Some(offset)) => {
                    let entries = length.div_ceil(cluster);
                    let mut remaining = length;
                    let _ =
                        visit_entries(source, Extent::new(offset, entries * ENTRY), |_, raw| {
                            let length = remaining.min(cluster);
                            remaining -= length;
                            let storage = raw
                                .and_then(|raw| layout.l2_storage(raw, &index.tables).ok())
                                .unwrap_or(Storage::Unknown);
                            disk.recover(length, storage, &mut buffer);
                            ControlFlow::Continue(())
                        });
                    disk.push(remaining, Storage::Unknown);
                }
                Some(None) => disk.push(length, layout.hole()),
                None => disk.push(length, Storage::Unknown),
            }
            left -= length;
        }
        disk.push(left, Storage::Unknown);
        Ok(disk)
    }
}

#[derive(Clone, Copy)]
enum Table {
    L1,
    L2,
}

impl Table {
    fn name(self) -> &'static str {
        match self {
            Self::L1 => "L1 table",
            Self::L2 => "L2 table",
        }
    }

    fn detail(self, entry: u64) -> Qcow2Detail {
        match self {
            Self::L1 => Qcow2Detail::L1 { entry },
            Self::L2 => Qcow2Detail::L2 { entry },
        }
    }

    fn storage(self, layout: &Layout, index: &Index, entry: u64) -> Result<Storage, &'static str> {
        match self {
            Self::L1 => layout
                .l1_target(entry)
                .map(|target| target.map_or(Storage::Zero, Storage::Plain)),
            Self::L2 => layout.l2_storage(entry, &index.tables),
        }
    }
}

impl Index {
    fn visit_tables(
        &self,
        source: &dyn BlockRead,
        layout: &Layout,
        mut visit: impl FnMut(Table, Extent, Option<u64>) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let lower = self
            .tables
            .range(..layout.l1.offset)
            .map(|(_, &extent)| (Table::L2, extent));
        let upper = self
            .tables
            .range(layout.l1.offset..)
            .map(|(_, &extent)| (Table::L2, extent));
        let tables = lower
            .chain(std::iter::once((Table::L1, layout.l1)))
            .chain(upper);
        for (table, extent) in tables {
            if matches!(table, Table::L1) {
                for (index, &entry) in self.l1.iter().enumerate() {
                    visit(
                        table,
                        Extent::new(extent.offset + index as u64 * ENTRY, ENTRY),
                        entry,
                    )?;
                }
            } else {
                visit_entries(source, extent, |at, entry| visit(table, at, entry))?;
            }
        }
        ControlFlow::Continue(())
    }
}

struct Scan<'a> {
    range: Extent,
    end: u64,
    sink: &'a mut dyn Sink<Candidate<Qcow2Detail>>,
    report: ScanReport,
}

impl Scan<'_> {
    fn unreadable(&mut self, location: Extent) {
        let start = location.offset.max(self.range.offset);
        let end = location
            .offset
            .saturating_add(location.length)
            .min(self.end);
        if start < end {
            let merged = self
                .report
                .unreadable
                .last_mut()
                .filter(|last| last.end() == Some(start));
            if let Some(last) = merged {
                last.length = end - last.offset;
            } else {
                self.report.unreadable.push(Extent::new(start, end - start));
            }
        }
    }

    fn emit(&mut self, location: Extent, detail: Qcow2Detail, failed: bool) -> ControlFlow<()> {
        if location.offset < self.range.offset || location.offset >= self.end {
            return ControlFlow::Continue(());
        }
        self.report.candidates += 1;
        self.sink
            .accept(Candidate {
                location,
                kind: CandidateKind::Structure,
                state: CandidateState::Live,
                integrity: if failed {
                    Integrity::Failed
                } else {
                    Integrity::Unchecked
                },
                name: None,
                size: None,
                detail,
            })
            .map_break(|()| {
                self.report.stopped_at = location.end();
            })
    }
}

impl SalvageAdapter for Qcow2Salvage {
    type Detail = Qcow2Detail;

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            missing: vec![
                Feature::DeletedCandidates,
                Feature::DeletedExtents,
                Feature::ClusterSteps,
                Feature::GeometryHypotheses,
            ],
        }
    }

    fn find_candidates(
        &self,
        source: &dyn BlockRead,
        range: Extent,
        sink: &mut dyn Sink<Candidate<Qcow2Detail>>,
    ) -> Result<ScanReport, SalvageError> {
        let end = range
            .end()
            .filter(|end| *end <= source.size_bytes())
            .ok_or(SalvageError::Bounds)?;
        let mut scan = Scan {
            range,
            end,
            sink,
            report: ScanReport::default(),
        };
        if range.length == 0 {
            return Ok(scan.report);
        }
        let decoded = match header(source) {
            Ok(decoded) => decoded,
            Err(damage) => {
                if damage.kind == DamageKind::Unreadable {
                    scan.unreadable(damage.location);
                }
                return Ok(scan.report);
            }
        };
        let record = decoded.1;
        let layout = Layout::new(decoded);
        if scan
            .emit(record, Qcow2Detail::Header, layout.is_err())
            .is_break()
        {
            return Ok(scan.report);
        }
        if let Ok(layout) = layout {
            let index = Index::new(source, &layout);
            let _ = index.visit_tables(source, &layout, |table, at, raw| match raw {
                Some(raw) => scan.emit(
                    at,
                    table.detail(raw),
                    table.storage(&layout, &index, raw).is_err(),
                ),
                None => {
                    scan.unreadable(at);
                    ControlFlow::Continue(())
                }
            });
        }
        Ok(scan.report)
    }

    fn walk_extents(
        &self,
        source: &dyn BlockRead,
        candidate: &Candidate<Qcow2Detail>,
    ) -> Result<ExtentWalk, SalvageError> {
        if candidate.state == CandidateState::Deleted {
            return Err(SalvageError::Unsupported(Feature::DeletedExtents));
        }
        if candidate
            .location
            .end()
            .is_none_or(|end| end > source.size_bytes())
        {
            return Err(SalvageError::Bounds);
        }
        let (table, entry) = match candidate.detail {
            Qcow2Detail::Header => {
                return Ok(ExtentWalk::contiguous(
                    vec![candidate.location],
                    candidate.location.length,
                    WalkEnd::Complete,
                ))
            }
            Qcow2Detail::L1 { entry } => (Table::L1, entry),
            Qcow2Detail::L2 { entry } => (Table::L2, entry),
        };
        let layout = header(source)
            .and_then(Layout::new)
            .map_err(|_| SalvageError::NoGeometry)?;
        let cluster = layout.header.cluster_size;
        // Candidate integrity includes collisions with all the discovered L2
        // tables. Recheck the entry's descriptor before using its offsets.
        let storage = match table {
            Table::L1 => layout
                .l1_target(entry)
                .map(|target| target.map_or(Storage::Zero, Storage::Plain)),
            Table::L2 => layout.l2_storage(entry, &BTreeMap::new()),
        };
        if candidate.integrity == Integrity::Failed {
            return Ok(ExtentWalk::contiguous(vec![], cluster, WalkEnd::Broken));
        }
        match storage {
            Ok(Storage::Plain(offset)) => {
                let available = cluster.min(source.size_bytes().saturating_sub(offset));
                let mut extents = Vec::<WalkExtent>::new();
                let mut end = if available == cluster {
                    WalkEnd::Complete
                } else {
                    WalkEnd::OutOfRange
                };
                let mut bytes = [0; BUFFER];
                let unit = match table {
                    Table::L1 => ENTRY as usize,
                    Table::L2 => SECTOR,
                };
                let _ = visit_payload(
                    source,
                    Extent::new(offset, available),
                    &mut bytes,
                    unit,
                    |at, bytes, length| {
                        let length = length as u64;
                        if bytes.is_some() {
                            let merged = extents
                                .last_mut()
                                .filter(|last| last.source.end() == Some(at));
                            if let Some(last) = merged {
                                last.source.length += length;
                            } else {
                                extents
                                    .push(WalkExtent::stored(at - offset, Extent::new(at, length)));
                            }
                        } else if !matches!(end, WalkEnd::Unreadable(_)) {
                            end = WalkEnd::Unreadable(Extent::new(at, length));
                        }
                        ControlFlow::Continue(())
                    },
                );
                Ok(ExtentWalk {
                    extents,
                    claimed: cluster,
                    end,
                })
            }
            Ok(Storage::Compressed(stored)) => {
                if stored.end().is_none_or(|end| end > source.size_bytes()) {
                    return Ok(ExtentWalk::contiguous(vec![], cluster, WalkEnd::OutOfRange));
                }
                if decode(
                    source,
                    stored,
                    cluster as usize,
                    layout.header.compression_type,
                )
                .is_err()
                {
                    return Ok(ExtentWalk::contiguous(vec![], cluster, WalkEnd::Broken));
                }
                Ok(ExtentWalk {
                    extents: vec![WalkExtent {
                        offset: 0,
                        source: stored,
                        uninitialized: false,
                        encoded: Some(Encoding::whole(layout.codec(), cluster)),
                    }],
                    claimed: cluster,
                    end: WalkEnd::Complete,
                })
            }
            Ok(Storage::Zero) => Ok(ExtentWalk::contiguous(vec![], 0, WalkEnd::Complete)),
            Ok(Storage::Unknown) | Err(_) => {
                Ok(ExtentWalk::contiguous(vec![], cluster, WalkEnd::Broken))
            }
        }
    }

    fn rebuild_tree(
        &self,
        source: &dyn BlockRead,
        candidates: &[Candidate<Qcow2Detail>],
    ) -> Result<Tree, SalvageError> {
        let layout = header(source).and_then(Layout::new).ok();
        let has_header = candidates
            .iter()
            .any(|c| matches!(c.detail, Qcow2Detail::Header));
        let mut l2_parents = BTreeMap::new();
        if let Some(layout) = &layout {
            for candidate in candidates {
                if let Qcow2Detail::L1 { entry } = candidate.detail {
                    if let Ok(Some(at)) = layout.l1_target(entry) {
                        l2_parents
                            .entry(at)
                            .or_insert_with(Vec::new)
                            .push(ParentClaim::live(Parent::Candidate(
                                candidate.location.offset,
                            )));
                    }
                }
            }
        }
        let nodes = candidates
            .iter()
            .map(|child| {
                let parents = match child.detail {
                    Qcow2Detail::Header => vec![ParentClaim::live(Parent::Root)],
                    Qcow2Detail::L1 { .. } if has_header => {
                        vec![ParentClaim::live(Parent::Candidate(0))]
                    }
                    Qcow2Detail::L1 { .. } => vec![],
                    Qcow2Detail::L2 { .. } => layout
                        .as_ref()
                        .and_then(|layout| {
                            let cluster = layout.header.cluster_size;
                            l2_parents.get(&(child.location.offset / cluster * cluster))
                        })
                        .cloned()
                        .unwrap_or_default(),
                };
                TreeNode {
                    candidate: child.location.offset,
                    parents,
                }
            })
            .collect();
        Ok(Tree { nodes })
    }

    fn report_damage(
        &self,
        source: &dyn BlockRead,
        sink: &mut dyn Sink<Damage>,
    ) -> Result<DamageReport, SalvageError> {
        let mut report = DamageReport::default();
        let mut emit = |found| {
            report.reported += 1;
            sink.accept(found).map_break(|()| report.stopped = true)
        };
        let layout = match header(source).and_then(Layout::new) {
            Ok(layout) => layout,
            Err(damage) => {
                let _ = emit(damage);
                return Ok(report);
            }
        };
        if let Err(err) = layout.header.check_table_layout() {
            if emit(damage(DamageKind::Malformed, layout.record, "header", err)).is_break() {
                return Ok(report);
            }
        }
        if (layout.header.is_corrupt() || layout.header.has_dirty_refcounts())
            && emit(damage(
                DamageKind::Recorded,
                layout.record,
                "header",
                "image records corruption or dirty refcounts",
            ))
            .is_break()
        {
            return Ok(report);
        }
        let index = Index::new(source, &layout);
        let mut buffer = [0; BUFFER];
        let visited = index.visit_tables(source, &layout, |table, at, raw| {
            let Some(raw) = raw else {
                return emit(damage(
                    DamageKind::Unreadable,
                    at,
                    table.name(),
                    "entry cannot be read",
                ));
            };
            let storage = match table.storage(&layout, &index, raw) {
                Ok(storage) => storage,
                Err(err) => return emit(damage(DamageKind::Malformed, at, table.name(), err)),
            };
            let stored = match storage {
                Storage::Plain(offset) => Extent::new(offset, layout.header.cluster_size),
                Storage::Compressed(stored) => stored,
                _ => return ControlFlow::Continue(()),
            };
            if stored.end().is_none_or(|end| end > source.size_bytes()) {
                return emit(damage(
                    DamageKind::Broken,
                    at,
                    table.name(),
                    "entry points past the source",
                ));
            }
            match (table, storage) {
                (_, Storage::Compressed(stored)) => {
                    match decode(
                        source,
                        stored,
                        layout.header.cluster_size as usize,
                        layout.header.compression_type,
                    ) {
                        Ok(_) => ControlFlow::Continue(()),
                        Err(fs_core::Error::Io(err))
                            if err.kind() == io::ErrorKind::InvalidData =>
                        {
                            emit(damage(DamageKind::Broken, at, table.name(), err))
                        }
                        Err(err) => emit(damage(
                            DamageKind::Unreadable,
                            stored,
                            "compressed cluster",
                            err,
                        )),
                    }
                }
                (Table::L2, Storage::Plain(_)) => {
                    visit_payload(source, stored, &mut buffer, SECTOR, |at, bytes, length| {
                        if bytes.is_none() {
                            emit(damage(
                                DamageKind::Unreadable,
                                Extent::new(at, length as u64),
                                "data cluster",
                                "data cannot be read",
                            ))
                        } else {
                            ControlFlow::Continue(())
                        }
                    })
                }
                _ => ControlFlow::Continue(()),
            }
        });
        if visited.is_continue() && layout.l1.length > index.l1.len() as u64 * ENTRY {
            let _ = emit(damage(
                DamageKind::Broken,
                layout.record,
                "L1 table",
                "table ends inside or past a missing entry",
            ));
        }
        Ok(report)
    }

    fn read_extent(
        &self,
        source: &dyn BlockRead,
        extent: Extent,
        offset: u64,
        output: &mut [u8],
    ) -> Result<usize, SalvageError> {
        let count = read_count(source, extent, extent.length, offset, output.len())?;
        if count > 0 {
            source
                .read_at(extent.offset + offset, &mut output[..count])
                .map_err(SalvageError::Device)?;
        }
        Ok(count)
    }

    fn read_encoded(
        &self,
        source: &dyn BlockRead,
        stored: Extent,
        encoding: &Encoding,
        offset: u64,
        output: &mut [u8],
    ) -> Result<usize, SalvageError> {
        let count = read_count(source, stored, encoding.length, offset, output.len())?;
        let cluster = encoding.decoded;
        if !(512..=1 << 21).contains(&cluster)
            || !cluster.is_power_of_two()
            || stored.length > 2 * cluster
            || encoding
                .offset
                .checked_add(encoding.length)
                .is_none_or(|end| end > cluster)
        {
            return Err(SalvageError::Bounds);
        }
        let codec = match encoding.codec.as_str() {
            "deflate" => 0,
            "zstd" => 1,
            _ => return Err(SalvageError::Unsupported(Feature::EncodedExtents)),
        };
        if count > 0 {
            let decoded =
                decode(source, stored, cluster as usize, codec).map_err(SalvageError::Device)?;
            let start = (encoding.offset + offset) as usize;
            output[..count].copy_from_slice(&decoded[start..start + count]);
        }
        Ok(count)
    }
}

fn read_count(
    source: &dyn BlockRead,
    stored: Extent,
    len: u64,
    offset: u64,
    capacity: usize,
) -> Result<usize, SalvageError> {
    if offset > len || stored.end().is_none_or(|end| end > source.size_bytes()) {
        return Err(SalvageError::Bounds);
    }
    Ok((len - offset).min(capacity as u64) as usize)
}
