// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack in your README.
//! Decode speed on many threads, with and without an index:
//! `cargo run --release --example resume_bench`. It needs x86-64 with AVX2.
#[cfg(target_arch = "x86_64")]
mod bench;

fn main() {
    #[cfg(target_arch = "x86_64")]
    bench::main();
    #[cfg(not(target_arch = "x86_64"))]
    println!("fast_bcpack::resume needs x86-64");
}
