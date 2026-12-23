//! The library's build ID (src/upgrade.rs): 128 random bits, new each time this script runs. Cargo
//! runs it once for each feature set and profile, again whenever a file compiled into the library
//! changes (the paths below, the vendored crates among them, and the other dependencies through
//! Cargo.lock), and whenever it rebuilds the script (a new compiler or new flags). So two different
//! libraries never share an ID; the same code built twice can get two, which only errs toward
//! refusing a write.
use std::hash::{BuildHasher, RandomState};

fn main() {
    for path in ["src", "docs/errors", "Cargo.toml", "Cargo.lock", "../src", "../Cargo.toml", "../vendor"] {
        println!("cargo:rerun-if-changed={path}");
    }
    // a RandomState's keys are fresh OS randomness in each process: two hashes under them are 128
    // bits no other run repeats
    let keys = RandomState::new();
    println!("cargo:rustc-env=BITBM25_BUILD_ID={:016x}{:016x}", keys.hash_one(0u8), keys.hash_one(1u8));
}
