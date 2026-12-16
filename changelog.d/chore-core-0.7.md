### Changed

- **Breaking:** the public Rust API now uses `rust-fs-core` 0.7 block-device traits, and the library, tests, and fuzz package resolve `rust-fs-core` 0.7.1.
- Callers that pass a core block device to QCOW2 must move to the 0.7 line.
- Enable core's `ffi` feature for the existing C API, and align the release workflow with rust-fs-core 0.7.1.
- The manifest stays at 0.7.0 until the release commit gathers this fragment into the next release, 0.8.0.
