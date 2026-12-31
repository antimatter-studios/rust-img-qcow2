//! `img.qcow2 read -o` writes through a private temporary file, never the
//! predictable `<dest>.partial` path a symlink or stale file could occupy.

use crate::common;

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const TOOL: &str = env!("CARGO_BIN_EXE_rust-img-qcow2");

fn img(args: &[&str]) -> Command {
    let mut cmd = Command::new(TOOL);
    cmd.arg("img").args(args);
    cmd
}

fn unique(tag: &str) -> std::path::PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "qcow2_cli_read_{}_{}_{}_{tag}",
        std::process::id(),
        stamp,
        n
    ))
}

fn sentinel_unchanged_after_read(output: &Path, partial: &Path, sentinel: &Path) {
    let image = common::tmp_path("cli-read-image");
    common::build_image(&image);
    std::fs::write(sentinel, b"SENTINEL-MUST-SURVIVE").unwrap();

    let out = img(&[
        image.to_str().unwrap(),
        "read",
        "--offset",
        "0",
        "--length",
        "4096",
        "-o",
        output.to_str().unwrap(),
    ])
    .output()
    .unwrap();
    assert!(
        out.status.success(),
        "read -o failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        common::read_region(sentinel, 0, b"SENTINEL-MUST-SURVIVE".len()),
        b"SENTINEL-MUST-SURVIVE",
        "read -o wrote through the predictable .partial path"
    );
    assert_eq!(
        common::read_region(output, 0, 4096),
        vec![0xAAu8; 4096],
        "the output file must still hold the guest bytes"
    );
    assert!(
        partial.exists(),
        "the pre-existing .partial path must not be deleted or replaced"
    );

    let _ = std::fs::remove_file(&image);
}

#[test]
fn read_output_does_not_clobber_a_preexisting_partial_file() {
    let dir = unique("stale");
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("out.raw");
    let partial = dir.join("out.raw.partial");
    std::fs::write(&partial, b"PREEXISTING").unwrap();
    sentinel_unchanged_after_read(&output, &partial, &partial);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn read_output_does_not_follow_a_partial_symlink() {
    let dir = unique("symlink");
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("out.raw");
    let partial = dir.join("out.raw.partial");
    let sentinel = dir.join("sentinel");
    std::os::unix::fs::symlink(&sentinel, &partial).unwrap();
    sentinel_unchanged_after_read(&output, &partial, &sentinel);
    let _ = std::fs::remove_dir_all(&dir);
}
