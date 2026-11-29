### Added

- `img_qcow2::salvage::Qcow2Salvage` rebuilds the active virtual disk from
  readable L1 and L2 entries. It reports damaged metadata and exposes a
  read-only disk that lists and refuses unknown guest ranges, while still
  returning readable data and known sparse zeros.
