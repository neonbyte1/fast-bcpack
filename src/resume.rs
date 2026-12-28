// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack in your README.
//! Decodes one chunk on many threads.
//!
//! A BCPack chunk has a single stream: which byte belongs to which lane
//! depends on every byte before it, so a decoder has to begin at byte 0.
//! [`Index::build`] decodes the chunk that way once, and every few thousand
//! blocks it saves what the rest of the decode depends on: the lanes, the
//! position in the stream, and the last 256 blocks, which is as far back as a
//! block can refer. After that, [`Batch`] decodes the pieces between those
//! places in any order, each on whichever thread takes it.
//!
//! The library starts no threads: every thread that calls [`Batch::run`]
//! takes pieces until none are left. This needs the AVX2 lane decoder, so
//! [`Index::build`] returns an error on a CPU without AVX2 and with the
//! feature `force-scalar`; [`crate::decode`] works on those.

use crate::format::Mode;
use crate::rans::avx2::{self, Start};
use crate::rans::RECORD_SLACK;
use crate::{Error, Ring, Tables};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

/// The places in one chunk that a decode can begin at, and the tables that go
/// with them: the saved blocks depend on both.
pub struct Index<'t> {
    mode: Mode,
    tables: &'t Tables,
    blocks: usize,
    every: usize,
    points: Vec<(Start, Ring)>,
}

impl<'t> Index<'t> {
    /// Decodes `src` into `dst`, whose length gives the block count, and saves
    /// a place to begin at every `every` blocks, a multiple of 256. After an
    /// error, `dst` holds unspecified blocks.
    pub fn build(
        mode: Mode,
        src: &[u8],
        dst: &mut [u8],
        tables: &'t Tables,
        every: usize,
    ) -> Result<Index<'t>, Error> {
        let (size, per) = (mode.block_bytes(), mode.symbols_per_block());
        let (blocks, lanes) = (dst.len() / size, mode.alphabet_bits());
        if every == 0 || !every.is_multiple_of(256) {
            return Err(Error::new("a piece is not a multiple of 256 blocks"));
        }
        if blocks == 0 || !dst.len().is_multiple_of(size) || blocks > u32::MAX as usize / 4 {
            return Err(Error::new(
                "the destination is not a whole number of blocks",
            ));
        }
        if !avx2::available() {
            return Err(Error::new("an index needs the AVX2 decoder"));
        }
        let mut ring = Ring::first(mode, tables).ok_or_else(|| Error::new("incomplete tables"))?;
        let mut start = Start::first(lanes, blocks * per);
        let mut records = vec![0; every.min(blocks) * per * lanes.len() + RECORD_SLACK];
        let mut points = Vec::with_capacity(blocks.div_ceil(every));
        for (k, out) in dst.chunks_mut(every * size).enumerate() {
            points.push((start.clone(), ring.clone()));
            let base = k * every;
            start
                .advance(src, per, (base + out.len() / size) * per, &mut records)
                .and_then(|()| ring.assemble(mode, &records, out, tables, base))
                .ok_or_else(|| Error::new("the chunk does not decode"))?;
        }
        Ok(Index {
            mode,
            tables,
            blocks,
            every,
            points,
        })
    }

    /// The number of pieces, each of which one thread decodes.
    pub fn pieces(&self) -> usize {
        self.points.len()
    }

    /// The memory the saved places take.
    pub fn bytes(&self) -> usize {
        self.points.len() * (size_of::<Start>() + self.points[0].1.bytes())
    }
}

/// A thread's working buffer, kept between batches.
#[derive(Default)]
pub struct Scratch(Vec<u8>);

struct Chunk<'a> {
    index: &'a Index<'a>,
    src: &'a [u8],
    dst: *mut u8,
}

/// Chunks that any number of threads decode together.
pub struct Batch<'a> {
    chunks: Vec<Chunk<'a>>,
    /// Chunk and piece numbers; `next` is the first one no thread has taken.
    jobs: Vec<(usize, usize)>,
    next: AtomicUsize,
    done: AtomicUsize,
    failed: AtomicBool,
}

// SAFETY: `dst` comes from a `&mut [u8]` borrowed for 'a, and each piece of it
// is written by the one thread that took the piece's number from `next`.
unsafe impl Sync for Batch<'_> {}
unsafe impl Send for Batch<'_> {}

impl<'a> Batch<'a> {
    /// Takes each chunk as its index, its bytes and its destination.
    pub fn new(
        chunks: impl IntoIterator<Item = (&'a Index<'a>, &'a [u8], &'a mut [u8])>,
    ) -> Result<Batch<'a>, Error> {
        let mut list = Vec::new();
        for (index, src, dst) in chunks {
            if dst.len() != index.blocks * index.mode.block_bytes() {
                return Err(Error::new("the destination does not fit the index"));
            }
            let dst = dst.as_mut_ptr();
            list.push(Chunk { index, src, dst });
        }
        Ok(Batch {
            jobs: (0..list.len())
                .flat_map(|c| (0..list[c].index.pieces()).map(move |k| (c, k)))
                .collect(),
            chunks: list,
            next: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
            failed: AtomicBool::new(false),
        })
    }

    /// Takes and decodes pieces until none are left or one does not decode.
    pub fn run(&self, scratch: &mut Scratch) {
        while !self.failed.load(Relaxed) {
            let Some(&(c, k)) = self.jobs.get(self.next.fetch_add(1, Relaxed)) else {
                return;
            };
            match self.piece(&self.chunks[c], k, &mut scratch.0) {
                Some(()) => self.done.fetch_add(1, Relaxed),
                None => return self.failed.store(true, Relaxed),
            };
        }
    }

    /// Decodes piece `k` of `chunk`. Only the thread that took it may call this.
    fn piece(&self, chunk: &Chunk, k: usize, records: &mut Vec<u8>) -> Option<()> {
        let index = chunk.index;
        let (mode, base) = (index.mode, k * index.every);
        let (size, per) = (mode.block_bytes(), mode.symbols_per_block());
        let blocks = index.every.min(index.blocks - base);
        let room = blocks * per * mode.alphabet_bits().len() + RECORD_SLACK;
        if records.len() < room {
            records.resize(room, 0);
        }
        let (mut start, mut ring) = index.points[k].clone();
        start.advance(chunk.src, per, (base + blocks) * per, records)?;
        // SAFETY: piece `k` of the destination, whose length `new` checked, and
        // which no other thread writes.
        let out =
            unsafe { std::slice::from_raw_parts_mut(chunk.dst.add(base * size), blocks * size) };
        ring.assemble(mode, records, out, index.tables, base)?;
        // Other bytes than the index was built from can give other lanes and
        // blocks, but the next piece begins with the saved ones.
        match index.points.get(k + 1) {
            Some(next) if !start.same(&next.0) || ring != next.1 => None,
            _ => Some(()),
        }
    }

    /// Whether every piece was decoded. Call it after every [`Batch::run`]
    /// has returned. After an error, the destinations hold unspecified blocks.
    pub fn finish(self) -> Result<(), Error> {
        if self.failed.into_inner() || self.done.into_inner() != self.jobs.len() {
            return Err(Error::new("a chunk does not decode, or not from its index"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode;

    fn on_threads(batch: Batch, threads: usize) -> Result<(), Error> {
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| batch.run(&mut Scratch::default()));
            }
        });
        batch.finish()
    }

    #[test]
    fn pieces_give_the_same_blocks_as_a_whole_decode() {
        if !avx2::available() {
            return;
        }
        let tables = encode::tables(3);
        for mode in Mode::ALL {
            for (seed, blocks, frag) in [
                (1, 1, 300),
                (2, 255, 300),
                (3, 256, 1),
                (4, 257, 7),
                (5, 5000, 300),
                (6, 9000, 20_000),
            ] {
                let (src, _) = encode::synthetic(mode, seed, blocks, frag, &tables);
                let want = crate::decode_chunk(mode, &src, blocks, &tables)
                    .unwrap()
                    .blocks;
                for every in [256, 1024, 4096] {
                    let mut first = vec![0; want.len()];
                    let index = Index::build(mode, &src, &mut first, &tables, every).unwrap();
                    assert!(first == want, "{mode:?}, {blocks} blocks, build");
                    assert_eq!(index.pieces(), blocks.div_ceil(every));
                    for threads in [1, 3] {
                        let (mut a, mut b) = (vec![0; want.len()], vec![0; want.len()]);
                        let chunks = [(&index, &src[..], &mut a[..]), (&index, &src, &mut b)];
                        on_threads(Batch::new(chunks).unwrap(), threads).unwrap();
                        assert!(a == want && b == want, "{mode:?}, {blocks} by {every}");
                    }
                }
            }
        }
    }

    #[test]
    fn other_bytes_are_refused_unless_they_give_the_blocks_of_a_whole_decode() {
        if !avx2::available() {
            return;
        }
        let tables = encode::tables(3);
        let mut rng = encode::Rng(0x51de);
        for mode in Mode::ALL {
            let blocks = 1500;
            let (src, _) = encode::synthetic(mode, 9, blocks, 300, &tables);
            let mut out = vec![0; blocks * mode.block_bytes()];
            let index = Index::build(mode, &src, &mut out, &tables, 256).unwrap();
            let shorter = [&src[..src.len() - 1], &src[..9], &[]].map(<[u8]>::to_vec);
            let mut inputs = shorter.to_vec();
            inputs.push(encode::synthetic(mode, 10, blocks, 300, &tables).0);
            for input in &inputs {
                let built = Index::build(mode, input, &mut out.clone(), &tables, 256);
                let whole = crate::decode_chunk(mode, input, blocks, &tables);
                assert_eq!(built.is_ok(), whole.is_ok(), "{mode:?}");
                let chunks = [(&index, &input[..], &mut out[..])];
                assert!(on_threads(Batch::new(chunks).unwrap(), 2).is_err());
            }
            for _ in 0..60 {
                let mut damaged = src.clone();
                damaged[rng.below(src.len() as u64) as usize] ^= 1 << rng.below(8);
                let chunks = [(&index, &damaged[..], &mut out[..])];
                if on_threads(Batch::new(chunks).unwrap(), 2).is_ok() {
                    let want = crate::decode_chunk(mode, &damaged, blocks, &tables);
                    assert!(out == want.unwrap().blocks, "{mode:?}");
                }
            }
        }
    }
}
