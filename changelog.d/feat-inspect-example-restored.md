### Added

- The `inspect` example is back (#173). It opens a QCOW2 with `Qcow2Reader::open`, probes its partition table and sniffs each partition's filesystem kind, now that `rust-disk-partitions` 0.9.0 builds against the same `rust-fs-core` 0.7 line as this crate.
