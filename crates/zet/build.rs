//! Build-time library discovery for the experimental `ghostty-vt` engine.
//!
//! The default ZET build has no Ghostty dependency at all: this script does
//! nothing unless the feature is enabled.
//!
//! With `--features ghostty-vt`, the pinned `libghostty-vt` must be named
//! explicitly:
//!
//! ```text
//! GHOSTTY_VT_LIB_DIR=/path/to/ghostty-<rev>/zig-out/lib \
//!     cargo build -p zet --features ghostty-vt
//! ```
//!
//! `GHOSTTY_VT_LIB_DIR` must be the directory that holds `libghostty-vt.so`
//! built from the pinned header revision. There is deliberately **no default
//! search path and no rpath into a developer checkout**: a build never picks
//! up an unrelated library by accident, and CI or packaging must name the
//! exact artifact it links.

fn main() {
    // Rebuild when the explicit location changes, and only then.
    println!("cargo:rerun-if-env-changed=GHOSTTY_VT_LIB_DIR");

    #[cfg(feature = "ghostty-vt")]
    {
        let lib_dir = std::env::var("GHOSTTY_VT_LIB_DIR").unwrap_or_else(|_| {
            panic!(
                "the `ghostty-vt` feature needs GHOSTTY_VT_LIB_DIR pointing at the pinned \
                 libghostty-vt build (the directory containing libghostty-vt.so)"
            )
        });
        if !std::path::Path::new(&lib_dir).is_dir() {
            panic!("GHOSTTY_VT_LIB_DIR is not a directory: {lib_dir}");
        }
        println!("cargo:rustc-link-search=native={lib_dir}");
        println!("cargo:rustc-link-lib=dylib=ghostty-vt");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{lib_dir}");
    }
}
