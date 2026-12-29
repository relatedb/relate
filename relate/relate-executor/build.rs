// The Vortex release the store compiles against decides two spellings nothing
// else can hide (see `src/graph/vortex_store/compat.rs`): the compare kernel's
// arity and which blocking runtime exists. The resolved lock is the one place
// that names the release whatever the build (workspace, or the packaged crate
// whose `Cargo.toml` cargo normalises), so the cfg is read from it here.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(vortex_099)");

    let lock = find_lock();
    println!("cargo::rerun-if-changed={}", lock.display());
    let lock =
        std::fs::read_to_string(&lock).expect("the Cargo.lock that pinned this build is readable");
    let version = vortex_version(&lock)
        .expect("the lock that pinned this build names the vortex package's version");
    let minor: u64 = version
        .split('.')
        .nth(1)
        .and_then(|minor| minor.parse().ok())
        .expect("the locked vortex version is a major.minor.patch version");
    if minor >= 99 {
        println!("cargo::rustc-cfg=vortex_099");
    }
}

/// The nearest `Cargo.lock` above the crate: the workspace's in a tree, the
/// one cargo generates beside a packaged crate's manifest.
fn find_lock() -> std::path::PathBuf {
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .expect("cargo sets CARGO_MANIFEST_DIR for a build script");
    let mut dir = std::path::Path::new(&manifest_dir);
    loop {
        let lock = dir.join("Cargo.lock");
        if lock.is_file() {
            return lock;
        }
        dir = dir.parent().expect("a Cargo.lock above the crate");
    }
}

/// The `version` of the lock's `vortex` package.
fn vortex_version(lock: &str) -> Option<&str> {
    let mut in_vortex = false;
    for line in lock.lines() {
        let line = line.trim();
        if line == "[[package]]" {
            in_vortex = false;
        } else if line == "name = \"vortex\"" {
            in_vortex = true;
        } else if let Some(version) = line.strip_prefix("version = \"") {
            if in_vortex {
                return version.split('"').next();
            }
        }
    }
    None
}
