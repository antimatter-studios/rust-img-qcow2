//! The stable-toolchain half of the fuzzing setup: replay the corpus,
//! then mutate it, and refuse if a decoder panics, hangs, or if the
//! suite quietly stopped doing any work.
//!
//! # Why there are two halves
//!
//! `fuzz/` holds `cargo-fuzz` targets. Those are the explorer: they run
//! for as long as you give them and find inputs nobody thought of. They
//! cannot be a required check, because how long they ran decides what
//! they found, and a fresh discovery would fail whichever unrelated
//! pull request happened to be open.
//!
//! This suite is the gate. Deterministic, on the stable toolchain, in
//! every pull request, reading the same `fuzz/corpus/` the explorer
//! does. Anything the explorer finds is committed there and replayed
//! here from then on.
//!
//! # Why the corpus is whole images
//!
//! Every field a qcow2 image controls is an offset or a shift used in
//! arithmetic -- `cluster_bits`, `l1_size`, `l1_table_offset`,
//! `refcount_table_offset` -- and none of that is reachable from a
//! header alone: the mapping is two levels of table, each read from an
//! offset the level above supplied. So the corpus holds five images
//! `qemu-img` wrote, and `image` mutates and opens them.
//!
//! One per shape that changes the read path: the default cluster size,
//! a small one, a version 2 file, a compressed one, and one with a
//! backing reference. A large cluster size is in the header corpus
//! only -- qcow2 gives the refcount table and each mapping level a
//! whole cluster of their own, so a 256 KiB cluster size makes a 1.8 MB
//! file out of two data clusters, which is most of a corpus for one
//! variant.
//!
//! # The corpus is an oracle
//!
//! `qemu-img` wrote a known pattern into each image: `A` at offset 0
//! and `B` at 500,000, with a hole between them.
//! `the_corpus_reads_back_what_qemu_img_wrote` checks that this crate
//! returns exactly that, so the reference implementation is the
//! standard on every pull request -- on a machine with no `qemu-img`
//! installed.
//!
//! # The corpus stays on disk
//!
//! Each seed is read through a `FileDevice` on its corpus file, and a
//! mutated case is that file with the few bytes the mutation changed laid
//! over it. No case holds a whole image: libtest runs this binary's tests
//! at once, and an image held per case is held per test in flight.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

// The bounded walk, shared verbatim with the explorer. See
// fuzz/shared/walk.rs for why it is included rather than depended on. The
// explorer's inputs arrive in memory, through `walk` and `Bytes`; this gate
// walks devices over the corpus files, through `walk_device`, so the
// in-memory half goes unused here.
#[allow(dead_code)]
mod shared {
    include!("../fuzz/shared/walk.rs");
}
use fs_core::{BlockDevice, BlockRead, Result as BlockResult};
use shared::walk_device;

/// Distinct starting points for the mutation stream. Fixed, so a
/// failure reproduces from the message alone.
const SEEDS: u64 = 6;

/// Mutated cases per (corpus file, seed) pair. Lower than the sibling
/// crates' because a case here opens and walks a whole filesystem
/// rather than parsing one structure.
const CASES_PER_SEED: usize = 128;

/// Below this, the suite is not doing its job.
const CASE_FLOOR: usize = 8_000;

/// Long enough that a loaded machine is never the reason, short enough
/// that a genuine hang is reported rather than left to the job timeout.
const DEADLINE: Duration = Duration::from_secs(180);

// ---------------------------------------------------------------- targets

struct Target {
    corpus: &'static str,
    name: &'static str,
    run: fn(Mutated),
}

fn targets() -> Vec<Target> {
    vec![
        Target {
            corpus: "image",
            name: "image",
            run: |case| walk_device(Arc::new(case)),
        },
        Target {
            corpus: "header",
            name: "header",
            run: |case| {
                if let Ok(header) = img_qcow2::Header::parse(&case.header()) {
                    let _ = header.check_supported();
                    let _ = header.check_writable();
                    let _ = header.l2_entries();
                    let _ = header.is_corrupt();
                    let _ = header.has_dirty_refcounts();
                }
            },
        },
    ]
}

// ---------------------------------------------------------------- corpus

fn corpus_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus")
}

/// Every seed in `corpus`, by name, with its file.
fn seeds(corpus: &str) -> Vec<(String, PathBuf)> {
    let dir = corpus_root().join(corpus);
    let mut out: Vec<(String, PathBuf)> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("reading the corpus directory {}: {e}", dir.display()))
        .map(|entry| {
            let path = entry.expect("corpus directory entry").path();
            let name = path
                .file_name()
                .expect("seed file name")
                .to_string_lossy()
                .into_owned();
            (name, path)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The seed file at `path`, opened read-only.
fn open_seed(path: &Path) -> Arc<fs_core::FileDevice> {
    Arc::new(
        fs_core::FileDevice::open(path)
            .unwrap_or_else(|e| panic!("opening the seed {}: {e}", path.display())),
    )
}

/// The most of a header seed read into memory: a header is a structure.
const HEADER_LIMIT: u64 = 64 * 1024;

/// A seed file with the bytes a mutation changed laid over it. Only the
/// changed bytes are held; every other byte is read from the file.
struct Mutated {
    seed: Arc<fs_core::FileDevice>,
    changed: BTreeMap<u64, u8>,
}

impl Mutated {
    fn new(seed: Arc<fs_core::FileDevice>) -> Self {
        Mutated {
            seed,
            changed: BTreeMap::new(),
        }
    }

    fn len(&self) -> usize {
        BlockRead::size_bytes(&*self.seed) as usize
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, at: usize) -> u8 {
        if let Some(&byte) = self.changed.get(&(at as u64)) {
            return byte;
        }
        let mut byte = [0u8; 1];
        BlockRead::read_at(&*self.seed, at as u64, &mut byte).expect("reading a seed byte");
        byte[0]
    }

    fn set(&mut self, at: usize, byte: u8) {
        self.changed.insert(at as u64, byte);
    }

    /// The whole case, for the header target, whose seeds are headers.
    fn header(&self) -> Vec<u8> {
        let len = self.size_bytes();
        assert!(
            len <= HEADER_LIMIT,
            "a header seed of {len} bytes: the header corpus holds structures, not images"
        );
        let mut bytes = vec![0u8; len as usize];
        self.read_at(0, &mut bytes).expect("reading a header seed");
        bytes
    }
}

impl BlockRead for Mutated {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> BlockResult<()> {
        // The seed answers first, so a read past its end is refused as a
        // real device refuses it.
        BlockRead::read_at(&*self.seed, offset, buf)?;
        let end = offset + buf.len() as u64;
        for (&at, &byte) in self.changed.range(offset..end) {
            buf[(at - offset) as usize] = byte;
        }
        Ok(())
    }

    fn size_bytes(&self) -> u64 {
        BlockRead::size_bytes(&*self.seed)
    }
}

// The default `write_at` returns `ReadOnly`, which keeps the gate
// read-only, as `Bytes` does for the explorer.
impl BlockDevice for Mutated {}

// ---------------------------------------------------------------- mutation

/// xorshift64*. Small, deterministic, and not a dependency.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next() % bound as u64) as usize
        }
    }
}

/// One mutation of a real structure or a real image, preserving length,
/// made in `out`, which holds the seed unchanged when it is called.
///
/// Length is preserved because a device answers a read past its end
/// with `ShortRead` before any of this code is reached -- a hostile
/// image controls what is in a block, not how many bytes the device
/// hands back.
///
/// The `header` bias exists because an image is mostly file data: a
/// uniformly random offset in a 48 KiB image lands in somebody's text
/// file nine times out of ten, where nothing parses it. Half the
/// mutations are aimed at the first two blocks, which is where the
/// superblock, the inode table and the directory blocks are.
fn mutate(out: &mut Mutated, rng: &mut Rng) {
    if out.is_empty() {
        return;
    }
    let metadata_end = out.len().min(8192);
    let region = if rng.next() & 1 == 0 {
        metadata_end
    } else {
        out.len()
    };

    match rng.below(5) {
        0 => {
            for _ in 0..=rng.below(8) {
                let at = rng.below(region);
                let flipped = out.get(at) ^ (1u8 << rng.below(8));
                out.set(at, flipped);
            }
        }
        1 => {
            let at = rng.below(region);
            let len = 1 + rng.below(16.min(out.len() - at));
            let fill = if rng.next() & 1 == 0 { 0x00 } else { 0xff };
            for i in at..at + len {
                out.set(i, fill);
            }
        }
        2 => {
            let width = [2usize, 4, 8][rng.below(3)];
            if out.len() >= width {
                let at = rng.below(region.saturating_sub(width) + 1) & !(width - 1);
                if at + width <= out.len() {
                    let value: u64 = match rng.below(4) {
                        0 => 0,
                        1 => 1,
                        2 => u64::MAX,
                        _ => rng.next(),
                    };
                    // Little-endian: every multi-byte field in partition table is.
                    for (i, &byte) in value.to_le_bytes()[..width].iter().enumerate() {
                        out.set(at + i, byte);
                    }
                }
            }
        }
        3 => {
            if out.len() >= 8 {
                let a = rng.below(region / 4) * 4;
                let b = rng.below(region / 4) * 4;
                if a + 4 <= out.len() && b + 4 <= out.len() {
                    for i in 0..4 {
                        let (x, y) = (out.get(a + i), out.get(b + i));
                        out.set(a + i, y);
                        out.set(b + i, x);
                    }
                }
            }
        }
        _ => {
            if out.len() >= 4 {
                let at = rng.below(region / 4) * 4;
                if at + 4 <= out.len() {
                    let word = u32::from_le_bytes(std::array::from_fn(|i| out.get(at + i)));
                    let delta = [1i64, -1, 2, -2, 255, -255][rng.below(6)];
                    let changed = (i64::from(word).wrapping_add(delta)) as u32;
                    for (i, &byte) in changed.to_le_bytes().iter().enumerate() {
                        out.set(at + i, byte);
                    }
                }
            }
        }
    }
}

/// The case in flight, readable even if the lock was poisoned by the
/// panic we are trying to describe.
fn describe(current: &Arc<Mutex<String>>) -> String {
    match current.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

// ---------------------------------------------------------------- tests

#[test]
fn every_target_has_a_corpus() {
    for target in targets() {
        assert!(
            !seeds(target.corpus).is_empty(),
            "the target {} reads fuzz/corpus/{}, which holds no seeds -- a target with an \
             empty corpus runs no cases and would pass in silence. Rebuild it with \
             scripts/make-fuzz-corpus.sh",
            target.name,
            target.corpus,
        );
    }
}

/// The corpus is an oracle, not just fuel.
///
/// `qemu-img` wrote `A` at offset 0 and `B` at 500,000 with a hole
/// between them, so this crate must return exactly that.
///
/// It also keeps a seed from quietly becoming unopenable: a mutation of
/// an image that no longer opens is also unopenable, so the corpus
/// would still be sitting there testing nothing.
#[test]
fn the_corpus_reads_back_what_qemu_img_wrote() {
    // The pattern scripts/make-fuzz-corpus.sh writes.
    const FIRST_AT: u64 = 0;
    const SECOND_AT: u64 = 500_000;
    const RUN: usize = 8_000;
    const HOLE_AT: u64 = 100_000;

    let images = seeds("image");
    assert!(
        images.len() >= 5,
        "only {} images; the corpus has shrunk",
        images.len()
    );

    for (name, path) in images {
        let dev: Arc<dyn BlockDevice> = open_seed(&path);

        // A backing chain cannot be resolved from a device: the backing
        // file is a NAME, and a name needs a filesystem to look it up
        // in. `open_on_device` says so rather than silently returning
        // the holes as zeros, which would be a read that quietly
        // omitted the data underneath. Asserted here so that if it ever
        // starts succeeding, something says so.
        if name.starts_with("backed") {
            let refused = img_qcow2::Qcow2Reader::open_on_device(dev)
                .err()
                .unwrap_or_else(|| {
                    panic!(
                        "{name}: opening a backed image on a device succeeded, but nothing \
                        on a device can resolve the backing name"
                    )
                });
            let said = refused.to_string();
            assert!(
                said.contains("backing"),
                "{name}: refused, but not for the backing chain: {said}"
            );
            continue;
        }

        let reader = img_qcow2::Qcow2Reader::open_on_device(dev)
            .unwrap_or_else(|e| panic!("{name}: an image qemu-img wrote would not open: {e}"));

        let mut buf = vec![0u8; RUN];
        reader
            .read_at(FIRST_AT, &mut buf)
            .unwrap_or_else(|e| panic!("{name}: reading the first run: {e}"));
        assert!(
            buf.iter().all(|b| *b == b'A'),
            "{name}: the run at {FIRST_AT} is not the one qemu-img wrote"
        );

        reader
            .read_at(SECOND_AT, &mut buf)
            .unwrap_or_else(|e| panic!("{name}: reading the second run: {e}"));
        assert!(
            buf.iter().all(|b| *b == b'B'),
            "{name}: the run at {SECOND_AT} is not the one qemu-img wrote"
        );

        // The hole between them reads as zeros rather than as whatever
        // was last in that cluster, which is the property an
        // unallocated cluster has and the one a mapping error breaks.
        let mut hole = vec![0xffu8; 4096];
        reader
            .read_at(HOLE_AT, &mut hole)
            .unwrap_or_else(|e| panic!("{name}: reading the hole: {e}"));
        assert!(
            hole.iter().all(|b| *b == 0),
            "{name}: the hole at {HOLE_AT} did not read as zeros"
        );
    }
}

#[test]
fn deterministic_mutations_of_real_images_are_survived() {
    let cases = Arc::new(AtomicUsize::new(0));
    let current = Arc::new(Mutex::new(String::from("(not started)")));
    let (done_tx, done_rx) = mpsc::channel();

    let hook_current = Arc::clone(&current);
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        eprintln!("\nfuzz gate: panicked at {}", describe(&hook_current));
        previous_hook(info);
    }));

    let worker_cases = Arc::clone(&cases);
    let worker_current = Arc::clone(&current);
    let worker = std::thread::spawn(move || {
        for target in targets() {
            for (seed_name, path) in seeds(target.corpus) {
                let seed = open_seed(&path);
                for start in 0..SEEDS {
                    let mut rng = Rng::new(start);
                    for case in 0..CASES_PER_SEED {
                        *worker_current.lock().expect("progress lock") =
                            format!("{} / {seed_name} / seed {start} / case {case}", target.name);
                        let mut mutated = Mutated::new(Arc::clone(&seed));
                        mutate(&mut mutated, &mut rng);
                        (target.run)(mutated);
                        worker_cases.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        let _ = done_tx.send(());
    });

    // A timeout means the worker is still running: a hang. A disconnect
    // means it panicked, and the panic is what is worth reporting.
    match done_rx.recv_timeout(DEADLINE) {
        Ok(()) => {}
        Err(mpsc::RecvTimeoutError::Disconnected) => {}
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Written to the process's stderr rather than through
            // `eprintln!`, which the harness captures into a buffer it
            // only prints when a test finishes -- and exiting here means
            // it never finishes.
            let _ = writeln!(
                std::io::stderr(),
                "\nhung: no progress for {:?} at {}\n\
                 A decoder did not return. A refcount or mapping table that points back \
                 at itself looks exactly like this.",
                DEADLINE,
                describe(&current),
            );
            let _ = std::io::stderr().flush();
            std::process::exit(1);
        }
    }

    let outcome = worker.join();
    let _ = std::panic::take_hook();
    if outcome.is_err() {
        panic!("a decoder panicked at {}", describe(&current));
    }

    let total = cases.load(Ordering::Relaxed);
    assert!(
        total >= CASE_FLOOR,
        "only {total} mutated cases ran, below the floor of {CASE_FLOOR} -- the target \
         list or the corpus has collapsed, and a suite that runs nothing passes quickly",
    );
    eprintln!("{total} mutated cases");
}

#[test]
fn the_gate_covers_every_explorer_target() {
    // The two tiers drift apart the moment somebody adds a cargo-fuzz
    // target and forgets that nothing gates it on the stable toolchain.
    let manifest =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/Cargo.toml"))
            .expect("reading fuzz/Cargo.toml");

    let explorer: Vec<String> = manifest
        .lines()
        .filter_map(|line| line.strip_prefix("name = \""))
        .filter_map(|rest| rest.strip_suffix('"'))
        .map(str::to_owned)
        .skip(1) // the package name is the first `name =` in the file
        .collect();

    assert!(
        !explorer.is_empty(),
        "fuzz/Cargo.toml declares no [[bin]] targets",
    );

    let gated: Vec<&str> = targets().iter().map(|t| t.name).collect();
    for name in &explorer {
        assert!(
            gated.contains(&name.as_str()),
            "fuzz/fuzz_targets/{name}.rs has no counterpart in this suite, so nothing \
             replays its corpus on the stable toolchain and anything it finds would only \
             stay fixed for as long as somebody keeps running the fuzzer by hand",
        );
    }
}

// ---------------------------------------------------------------------------
// The fuzz crate is for THIS crate, which means the same core (qcow2#118)
// ---------------------------------------------------------------------------

/// `fuzz/Cargo.toml` AND `Cargo.toml` NAME ONE VERSION OF `rust-fs-core`.
///
/// The fuzz crate is a separate package with its own manifest and lockfile, so
/// nothing about bumping the parent's dependency points at the child's. Across
/// the four image crates the two had drifted in four different ways — the
/// parent at `0.2.13` and the children at `0.2.10` or `0.2.12` — while every
/// `fuzz.yml` already checked core out at `v0.2.13`.
///
/// It was green the whole time, which is the problem: `version = "0.2.10"` is
/// a caret requirement that `0.2.13` satisfies, the `path` source is what
/// cargo really uses, and `cargo fuzz run` is not passed `--locked`, so the
/// stale lockfile is rewritten in place. The day core reaches `0.3.0` the
/// parent resolves and the fuzz crate does not, and the failure surfaces in a
/// nightly cron naming a version requirement rather than the bump behind it.
///
/// A CONSTRAINT, NOT A LOCKFILE ENTRY. What is compared is the `version` field
/// in the two manifests; the lockfiles follow from them, and `fuzz/Cargo.lock`
/// is rewritten by any `cargo fuzz` invocation anyway.
#[test]
fn the_fuzz_crate_requires_the_same_core_as_this_one() {
    fn core_requirement(manifest: &str, what: &str) -> String {
        let table: toml::Table = std::fs::read_to_string(manifest)
            .unwrap_or_else(|e| panic!("read {manifest}: {e}"))
            .parse()
            .unwrap_or_else(|e| panic!("{manifest} parses as TOML: {e}"));
        let dependencies = table
            .get("dependencies")
            .and_then(toml::Value::as_table)
            .unwrap_or_else(|| panic!("{what} has no [dependencies]"));
        let entry = dependencies
            .get("rust-fs-core")
            .unwrap_or_else(|| panic!("{what} does not depend on rust-fs-core"));
        entry
            .get("version")
            .and_then(toml::Value::as_str)
            .unwrap_or_else(|| {
                panic!(
                    "{what}'s rust-fs-core entry has no `version` field. A bare \
                     `path` dependency passes every check in this file while \
                     saying nothing about which core it is for."
                )
            })
            .to_owned()
    }

    let root = env!("CARGO_MANIFEST_DIR");
    let parent = core_requirement(&format!("{root}/Cargo.toml"), "Cargo.toml");
    let fuzz = core_requirement(&format!("{root}/fuzz/Cargo.toml"), "fuzz/Cargo.toml");

    assert_eq!(
        fuzz, parent,
        "fuzz/Cargo.toml requires rust-fs-core {fuzz:?} and Cargo.toml requires \
         {parent:?}. Caret matching hides this until core's minor moves, and \
         then it fails inside a nightly cron rather than in a pull request. \
         Move both together, and refresh fuzz/Cargo.lock."
    );
}
