//! The same source built in two directories must give the same binary: a release is compared
//! and cached by its hash. `env!("CARGO_MANIFEST_DIR")` outside a test compiles the build's
//! directory in.
//!
//! Release builds only (every Makefile test target passes `--release`): a debug build's
//! symbols name its directory whatever the source does.
#![cfg(not(debug_assertions))]

#[test]
fn the_binary_does_not_name_the_directory_it_was_built_in() {
    let binary = std::fs::read(env!("CARGO_BIN_EXE_fcvm")).unwrap();
    let holds = |text: &str| {
        binary
            .windows(text.len())
            .any(|bytes| bytes == text.as_bytes())
    };
    // Text the binary is known to hold, so a scan that finds nothing fails here.
    assert!(
        holds("rootfs-config.toml"),
        "the scan does not read the binary"
    );
    assert!(
        !holds(env!("CARGO_MANIFEST_DIR")),
        "fcvm holds the path of the directory it was built in, {}",
        env!("CARGO_MANIFEST_DIR")
    );
}
