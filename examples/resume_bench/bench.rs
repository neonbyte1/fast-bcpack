// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack in your README.
//! Decode speed of one chunk of 524,288 blocks, and of 32 of them, from an
//! index. The baseline is `fast_bcpack::decode` into a buffer that is already
//! in memory, and each output is compared with the baseline's.
use fast_bcpack::format::Mode;
use fast_bcpack::resume::{Batch, Index, Scratch};
use fast_bcpack::{decode, encode, Tables};
use std::sync::atomic::{AtomicUsize, Ordering::*};
use std::sync::{Barrier, Mutex};
use std::time::Instant;

const BLOCKS: usize = 524_288;

fn best(secs: f64, mut f: impl FnMut() -> f64) -> f64 {
    let (start, mut best) = (Instant::now(), f64::MAX);
    while start.elapsed().as_secs_f64() < secs {
        best = best.min(f());
    }
    best
}

/// The best time in which `threads` threads, which are already running and
/// wait for work in a loop, decode the chunk into each of `outs`.
fn timed(
    threads: usize,
    index: &Index,
    src: &[u8],
    outs: &mut [Vec<u8>],
    tables: &Tables,
    secs: f64,
) -> f64 {
    let round = AtomicUsize::new(0);
    let left = AtomicUsize::new(0);
    let work: Mutex<Option<std::sync::Arc<Batch>>> = Mutex::new(None);
    const STOP: usize = usize::MAX;
    std::thread::scope(|s| {
        for _ in 1..threads {
            s.spawn(|| {
                let (mut seen, mut scratch) = (0, Scratch::default());
                loop {
                    let now = round.load(Acquire);
                    if now == STOP {
                        return;
                    }
                    if now == seen {
                        std::hint::spin_loop();
                        continue;
                    }
                    seen = now;
                    let batch = work.lock().unwrap().clone().unwrap();
                    batch.run(&mut scratch);
                    drop(batch);
                    left.fetch_sub(1, Release);
                }
            });
        }
        let mut scratch = Scratch::default();
        let mut turn = 0;
        // The batch borrows the outputs again on every turn; no thread holds
        // an older one once `left` is 0.
        let outs: *mut [Vec<u8>] = outs;
        let time = best(secs, || {
            // SAFETY: as said above, the last turn's borrows are gone.
            let outs = unsafe { &mut *outs };
            let chunks = outs.iter_mut().map(|o| (index, src, &mut o[..]));
            let batch = std::sync::Arc::new(Batch::new(chunks, tables).unwrap());
            *work.lock().unwrap() = Some(batch.clone());
            left.store(threads - 1, Relaxed);
            turn += 1;
            let t = Instant::now();
            round.store(turn, Release);
            batch.run(&mut scratch);
            while left.load(Acquire) != 0 {
                std::hint::spin_loop();
            }
            let time = t.elapsed().as_secs_f64();
            *work.lock().unwrap() = None;
            std::sync::Arc::into_inner(batch).unwrap().finish().unwrap();
            time
        });
        round.store(STOP, Release);
        time
    })
}

/// The time `decode` takes for the chunk into each of `outs`, a whole chunk a
/// thread. Each thread first decodes one chunk that is not timed, so that its
/// working buffer is in memory.
fn each_whole(threads: usize, bc: u8, src: &[u8], outs: &mut [Vec<u8>], tables: &Tables) -> f64 {
    let bytes = outs[0].len();
    let outs: Vec<_> = outs.iter_mut().map(Mutex::new).collect();
    let next = AtomicUsize::new(0);
    let (begin, end) = (Barrier::new(threads + 1), Barrier::new(threads + 1));
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                decode(bc, src, &mut vec![0; bytes], tables).unwrap();
                begin.wait();
                while let Some(out) = outs.get(next.fetch_add(1, Relaxed)) {
                    decode(bc, src, &mut out.lock().unwrap(), tables).unwrap();
                }
                end.wait();
            });
        }
        begin.wait();
        let t = Instant::now();
        end.wait();
        t.elapsed().as_secs_f64()
    })
}

pub fn main() {
    let tables = encode::tables(1);
    let all = std::thread::available_parallelism().map_or(1, |n| n.get());
    println!("GB/s of output; x = times decode() on one thread; {all} threads");
    println!(
        "{:5}{:>9}{:>9}{:>9}{:>16}{:>16}{:>18}{:>18}",
        "",
        "decode()",
        "build",
        "index %",
        "1 chunk, 1 thr.",
        "1 chunk, all",
        "32, decode()",
        "32, pieces"
    );
    for (bc, mode) in [1, 2, 3, 4, 5, 6, 7].into_iter().zip(Mode::ALL) {
        let (src, _) = encode::synthetic(mode, 7, BLOCKS, 4096, &tables);
        let bytes = BLOCKS * mode.block_bytes();
        let mut want = vec![1u8; bytes];
        let base = best(1.5, || {
            let t = Instant::now();
            decode(bc, &src, &mut want, &tables).unwrap();
            t.elapsed().as_secs_f64()
        });
        let mut first = vec![0u8; bytes];
        let mut index = None;
        let build = best(0.5, || {
            let t = Instant::now();
            index = Some(Index::build(mode, &src, &mut first, &tables, 4096).unwrap());
            t.elapsed().as_secs_f64()
        });
        let index = index.unwrap();
        assert!(first == want);
        print!(
            "{:5}{:>9.3}{:>9.3}{:>9.1}",
            mode.name(),
            bytes as f64 / base / 1e9,
            bytes as f64 / build / 1e9,
            index.bytes() as f64 / bytes as f64 * 100.0
        );
        for (threads, copies, pieces) in [
            (1, 1, true),
            (all, 1, true),
            (all, 32, false),
            (all, 32, true),
        ] {
            let mut outs: Vec<Vec<u8>> = (0..copies).map(|_| vec![1u8; bytes]).collect();
            let time = if pieces {
                timed(threads, &index, &src, &mut outs, &tables, 1.5)
            } else {
                best(1.5, || each_whole(threads, bc, &src, &mut outs, &tables))
            };
            assert!(
                outs.iter().all(|o| *o == want),
                "{mode:?}, {threads} threads"
            );
            let speed = bytes as f64 * copies as f64 / time;
            print!(
                "{:>w$.2} {:>6.1}x",
                speed / 1e9,
                speed / (bytes as f64 / base),
                w = if copies == 1 { 8 } else { 10 }
            );
        }
        println!();
    }
}
