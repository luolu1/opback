fn main() {
    println!("cargo:rerun-if-env-changed=OPBACK_VERSION");
    let version = std::env::var("OPBACK_VERSION").unwrap_or_else(|_| "dev".to_string());
    // Part of the build-script output so a version change invalidates the cache.
    println!("cargo:rustc-env=OPBACK_BUILD_VERSION={}", version);
}
