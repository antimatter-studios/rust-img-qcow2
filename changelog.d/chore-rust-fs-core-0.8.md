### Changed

- **Breaking:** the crate resolves `rust-fs-core` 0.8.1, so callers passing a core block device to QCOW2 must move to the 0.8 line.
- The fuzz package and the release workflow resolve and pin the same `rust-fs-core` 0.8.1 release.
