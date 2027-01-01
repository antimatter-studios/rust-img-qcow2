### Added

- The `inspect` example is back (#173). It opens a QCOW2 with `Qcow2Reader::open`, probes its partition table and sniffs each partition's filesystem kind through `rust-disk-partitions` 0.9.0, with a local adapter bridging its `rust-fs-core` 0.7 `BlockRead` to this crate's 0.8 core.
