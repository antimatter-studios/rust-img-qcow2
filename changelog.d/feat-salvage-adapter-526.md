### Added

- `img_qcow2::salvage::Qcow2Salvage` rebuilds the active virtual disk from
  readable L1 and L2 entries. It reports damaged metadata and exposes a
  read-only disk that lists and refuses unknown guest ranges, while still
  returning readable data and known sparse zeros.

### Removed

- The `inspect` example, which listed an image's partitions, is gone. It
  needed `rust-disk-partitions`, which builds only against `rust-fs-core`
  0.3, and one program cannot link that beside 0.5.
