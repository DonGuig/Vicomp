// Exports the target triple being compiled for, so a debug build can find its
// vendored tools under the triple-suffixed names cargo-packager requires
// (see `locate_bundled` in src/lib.rs). Cargo only hands TARGET to build scripts.
fn main() {
    let target = std::env::var("TARGET").expect("cargo always sets TARGET for build scripts");
    println!("cargo:rustc-env=VICOMP_TARGET={target}");
}
