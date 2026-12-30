// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack in your README.
//! `decode` where large allocations fail: a typed error or the right blocks, never an abort.

use fast_bcpack::{decode, encode, format::Mode};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

/// An allocation that grows with the chunk; the decoders' fixed ones are smaller.
const LARGE: usize = 100_000;
const BLOCKS: usize = 16_384;

struct Failing;

thread_local! {
    /// Bit n: this thread's large allocation n from now fails.
    static FAIL: Cell<u32> = const { Cell::new(0) };
}

// SAFETY: every call goes to the system allocator unchanged, or fails.
unsafe impl GlobalAlloc for Failing {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() >= LARGE {
            let fail = FAIL.try_with(|f| f.replace(f.get() >> 1) & 1 != 0);
            if fail.unwrap_or(false) {
                return std::ptr::null_mut();
            }
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static FAILING: Failing = Failing;

#[test]
fn a_failed_allocation_is_a_typed_error() {
    let t = encode::tables(1);
    for mode in Mode::ALL {
        let (stream, _) = encode::synthetic(mode, 9, BLOCKS, 300, &t);
        let bc = mode.codec() / 4;
        let mut want = vec![0; BLOCKS * mode.block_bytes()];
        decode(bc, &stream, &mut want, &t).unwrap();
        let mut refused = 0;
        // The records fail, then every choice of the general path's buffers.
        for fail in (1..32u32).step_by(2) {
            // A thread of its own: `decode` keeps its records between calls.
            let (stream, t, want) = (&stream, &t, &want);
            let failed = std::thread::scope(|s| {
                let run = s.spawn(move || {
                    let mut dst = vec![7; want.len()];
                    FAIL.set(fail);
                    let result = decode(bc, stream, &mut dst, t);
                    let failed = result.is_err();
                    FAIL.set(0);
                    match result {
                        Ok(()) => assert!(dst == *want, "{mode:?}, {fail:b}"),
                        Err(e) => {
                            assert!(e.is_out_of_memory(), "{mode:?}, {fail:b}: {e}");
                            assert!(dst.iter().all(|&b| b == 7), "{mode:?}: a refusal wrote");
                        }
                    }
                    failed
                });
                run.join().unwrap()
            });
            refused += u32::from(failed);
        }
        assert!((1..16).contains(&refused), "{mode:?}: {refused} of 16");
    }
    let cut = decode(1, &[0; 9], &mut [0; 8], &t).unwrap_err();
    assert!(!cut.is_out_of_memory(), "{cut}");
}
