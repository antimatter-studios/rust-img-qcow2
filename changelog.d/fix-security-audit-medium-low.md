### Fixed

- Backing-file paths are confined to the image directory: absolute paths, traversal outside it, and non-regular backing files such as FIFOs are refused.
- Out-of-range `refcount_order` values are refused during header parsing instead of overflowing a shift or miscomputing refcount widths.
- `img.qcow2 read -o` writes through a private temporary file with an unpredictable name instead of a followable `.partial` path.
