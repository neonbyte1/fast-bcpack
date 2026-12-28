# fast-bcpack

Fast decoder for **BCPack**, the rANS entropy codec that the Xbox Series X|S Media Decompression Unit (MDU) uses for block-compressed (`BC1`-`BC7`) textures. A Rust library that turns a chunk's entropy-coded bytes back into BCn blocks on the CPU, four to five times as fast as the decoder it grew from.

fast-bcpack is a fork of [bcpack-rs](https://github.com/Ahmet-Dedeler/bcpack-rs) by Ahmet Dedeler, which worked out the format and wrote the decoder this one is built on. The fork keeps that decoder's structure and tests, rewrites its hot paths, and reads the format's constant tables from the file Xbox ports already ship, so a port can switch to it without converting anything.

Source is offered under `MIT OR Apache-2.0`. The repository contains no game data and none of the format's tables; committed tests use synthetic streams and tables.

## Usage

```toml
[dependencies]
fast-bcpack = "0.2"
```

It builds with Rust 1.88 or newer.

Ports that decode BCPack ship the format's constant tables as one file, `bcpack-tables.bin` (77,982 bytes). Pass it to `Tables::parse`, which checks it, then decode a stream into a buffer whose length gives the block count:

```rust
let tables = fast_bcpack::Tables::parse(&std::fs::read("bcpack-tables.bin")?)?;
let mut blocks = vec![0u8; block_count * 16]; // 8 bytes a block for BC1 and BC4
fast_bcpack::decode(7, &chunk, &mut blocks, &tables)?; // BC number: 1-5, 6 (BC6H) or 7
```

`decode` writes the blocks straight into that buffer and leaves it untouched on an error. Each thread keeps its working buffer between calls, up to 8 MiB, so a thread decodes a chunk no larger than one it decoded before without allocating.

On x86-64 the decoder selects AVX2 at run time when supported; on aarch64 it uses NEON, which every such CPU has. If you want to compare the scalar lane decoder on the same CPU, run your benchmark again with `--features fast-bcpack/force-scalar`. This opt-in feature disables the AVX2 and NEON lane decoders. Both paths still decode records, and BC7 packing can still use BMI2. It leaves the CPU features available to the rest of the process unchanged. Cargo unifies features, so all users of this version in the build share the selection.

The file has no BC2 tables. Ports keep them apart, as a rank table and a dictionary, and `with_bc2` takes them in that shape:

```rust
let tables = tables.with_bc2(&BC2_RANK, &BC2_DICTIONARY)?; // [[u8; 4]; 256], [([u8; 16], [u8; 6], [u8; 16]); 255]
```

`decode_chunk` decodes the same streams and also reports what the chunk used, for diagnostics.

A port with a BCPack decoder of its own can swap it for this crate without touching its callers: see [examples/MIGRATING.md](examples/MIGRATING.md).

### One chunk on many threads

A chunk is one stream, so `decode` has to start at its first byte and uses one thread. If you decode the same chunk more than once, `resume` can save places to start from during the first decode, and later decodes then use as many threads as you give them. It needs x86-64 with AVX2.

```rust
use fast_bcpack::format::Mode;
use fast_bcpack::resume::{Batch, Index, Scratch};

// Decodes the chunk on this thread and saves a place every 4,096 blocks.
let index = Index::build(Mode::Bc7, &chunk, &mut blocks, &tables, 4096)?;

// Later: every thread that calls `run` takes pieces until none are left.
let batch = Batch::new([(&index, &chunk[..], &mut blocks[..])])?;
std::thread::scope(|s| {
    for _ in 0..threads {
        s.spawn(|| batch.run(&mut Scratch::default()));
    }
});
batch.finish()?;
```

An index stays in memory, borrows the tables it was built with, and belongs to the bytes it was built from: `finish` returns an error for other bytes, unless they decode to what `decode` gives for them. Keep the threads and their `Scratch` between batches, because starting threads can take longer than decoding a small chunk. With a single thread, `decode` is the better choice: `Batch` is about as fast, and up to 13% slower for BC1 and BC4.

## Speed

475 texture requests from a retail title (every 32nd of 15,188 recorded), decoded on a Ryzen 5 3500X with Rust 1.100, every output byte matching larp's decoder:

| Decoder | All, 1 thread | BC1 | BC7 | All, 6 threads |
|---|---|---|---|---|
| bcpack-rs 95da8ca | 37 MB/s | 40 MB/s | 23 MB/s | 99 MB/s |
| fast-bcpack | 203 MB/s | 231 MB/s | 92 MB/s | 529 MB/s |

That sample has too few BC5 and BC6H requests to time, so they have slices of their own:

| Decoder | BC5, 37 requests | BC6H, 20 requests |
|---|---|---|
| bcpack-rs 95da8ca | 49 MB/s | 23 MB/s |
| fast-bcpack | 203 MB/s | 151 MB/s |

Throughput is of decoded bytes, the median of three interleaved runs. In other sessions bcpack-rs reached 51 MB/s on the same sample; fast-bcpack stays at 198-204 MB/s.

The gains come from:

- stepping all 16 rANS lanes at once in AVX2 or NEON vectors, falling back to the scalar decoder for anything unusual and on CPUs with neither;
- writing each decoded symbol straight into a record per block, instead of lane arrays that are gathered back later;
- rebuilding blocks a word at a time: BC1 endpoints and pixels, BC3/BC4/BC5 half-blocks, BC6H index predictors, BC7 endpoint rows and index sets.

That sample has no BC2. On synthetic chunks BC2 decodes as fast as BC3: `cargo run --release --example synth_bench` times every format, with no game data.

On an Apple M1 Pro the NEON decoder makes whole chunks of that benchmark decode 1.9 to 3.5 times as fast as the scalar one (`--features force-scalar`): BC1 and BC4 up to 2.7 times, BC2 3.5, BC3 and BC5 3.0, BC6H 2.5 and BC7 2.2.

An index lets many threads share one chunk (see [above](#one-chunk-on-many-threads)). On a Ryzen 9 7950X (16 cores, 32 threads, Windows 11, Rust 1.98) and synthetic chunks of 524,288 blocks with a place every 4,096, in GB/s of output:

| | BC1 | BC2 | BC3 | BC4 | BC5 | BC6H | BC7 |
|---|---|---|---|---|---|---|---|
| one chunk, `decode` on 1 thread | 0.42 | 0.35 | 0.35 | 0.42 | 0.38 | 0.20 | 0.19 |
| one chunk, `Index::build` on 1 thread | 0.36 | 0.37 | 0.36 | 0.36 | 0.39 | 0.21 | 0.19 |
| one chunk, `Batch` on 32 threads | 6.59 | 6.56 | 6.35 | 7.03 | 7.39 | 4.14 | 3.73 |
| 32 chunks, `decode` on 32 threads | 5.55 | 3.89 | 4.35 | 5.52 | 4.39 | 2.88 | 2.71 |
| 32 chunks, `Batch` on 32 threads | 6.93 | 6.82 | 6.71 | 6.97 | 7.25 | 4.12 | 3.75 |
| memory for the index, % of the output | 11.5 | 8.9 | 8.9 | 17.8 | 8.9 | 15.1 | 24.9 |

`cargo run --release --example resume_bench` measures these numbers.

## Status

**BC1-BC5, BC6H and BC7 decode with the format's constant tables, which the caller supplies.** The crate ships none of them. Darner's 1,076 synthetic cases with GDK `BCPackDecompress` output, across all seven formats, decode byte for byte (checked locally; the cases are GPL, so they stay out of this repository).

| Part | Status |
|---|---|
| Entropy layer (rANS) | **Exact.** Microsoft's MDU tables from the public [`silicon-rans`](https://github.com/microsoft/silicon-rans) Verilog (MIT), a clock-for-clock port of its lane decoder, bytes fed in lane order (8 per clock) with all lanes (12 or 16) in lockstep. Every lane must consume exactly its byte budget and end in a legal state, so a wrong rule fails loudly |
| BC1 (`fast_bcpack::bc1`) | Endpoint/index presets and quadrant ranks. Pre-chunk index references are reconstructed; incomplete tables refuse the chunks that reach a missing entry. |
| BC2 (`fast_bcpack::bc2`) | Explicit 4-bit alpha predicted with the endpoints, BC1 colour with quadrant ranks. |
| BC3, BC4, BC5 (`fast_bcpack::bcn`) | Block reconstruction with pair/quadrant ranks and dictionaries. The audit compared 3 BC3, 77 BC4 and 13 BC5 chunks byte for byte with independent SDK results; all agreed. |
| BC7 (`fast_bcpack::bc7`) | Block reconstruction, controls and dictionary support. All 28 replayed audit chunks agreed byte for byte with independent SDK results. Unknown controls or dictionary precision cause refusal. |
| BC6H (`fast_bcpack::bc6h`) | Native reconstruction of all 14 modes, endpoint/index prediction and preset histories. |

High-level `decode` / `decode_chunk` refuse unknown dependencies. Low-level `assemble` remains a diagnostic API: callers must inspect its unknown counts before using the bytes.

## Layout

- `src/rans.rs`: the clocked MDU rANS decoder (12, 15 or 16 lanes; a reference version generic over the byte source, and a fast slice version; tests check they agree)
- `src/format.rs`: mode metadata (BC1/BC3/BC4/BC5/BC6H/BC7), lane widths, back-reference and dictionary addressing
- `src/bc1.rs`: lane symbols to BC1 blocks (back references, preset window, quadrant codebook)
- `src/bc2.rs`: lane symbols to BC2 blocks (explicit alpha, BC1 colour, 255-entry dictionary)
- `src/bcn.rs`: lane symbols to BC3, BC4 and BC5 blocks (pair ranks, BC3 quadrant ranks, 255-entry dictionaries)
- `src/bc6h.rs`, `src/bc6h_layout.rs`: BC6H reconstruction and public field layouts
- `src/bc7.rs`: lane symbols to BC7 blocks (control codes, 255-entry dictionary, BC7 block pack/unpack)
- `src/encode.rs`: synthetic stream encoder and table file for tests (reverse rANS per fragment, interleaved by replaying the feeder)
- `src/tables.rs`: generated from `mdu_minirans.v` by `tools/gen_tables.py`
- `src/table_file.rs`: `Tables::parse`, the format's constant tables from the file ports ship
- `src/resume.rs`: one chunk on many threads, from places saved during its first decode

## Tests

```bash
cargo test --locked --release
```

The tests check the Verilog table checksum, that the reciprocal inverse equals exact division for every model and cf, synthetic round trips through the encoder (random symbols, all 16 models, alphabet narrowing, 2- and 3-byte headers, multi-fragment lanes, padding, truncation), that the fast and reference decoders agree clock for clock, reading the table file and refusing malformed ones, the block assembly on hand-built cases, and golden SHA-256 hashes of decoded synthetic output. Tests on our own encoder's streams only show that the decoder is self-consistent.

`tests/holyroses/` holds 48 synthetic streams by HolyRoses (BC1, BC3-BC5, BC6H and BC7; MIT, see `THIRD_PARTY_NOTICES.md`) with hashes of their symbols and of the GDK decoder's output. The symbols are checked in every run; the blocks need the format's tables:

```bash
BCPACK_TABLES=path/to/bcpack-tables.bin cargo test --release --test holyroses -- --ignored
```

## Credits

- [bcpack-rs](https://github.com/Ahmet-Dedeler/bcpack-rs) by Ahmet Dedeler: the format work, the decoder and tests this crate is built on, and the audit against SDK output. Its [spec](https://github.com/Ahmet-Dedeler/bcpack-rs/blob/master/docs/BCPACK_SPEC.md) and [findings](https://github.com/Ahmet-Dedeler/bcpack-rs/blob/master/docs/findings/bc345-bc7.md) document the format.
- Microsoft [`silicon-rans`](https://github.com/microsoft/silicon-rans) (MIT): the reference MDU rANS decoder and its exact model tables. See `THIRD_PARTY_NOTICES.md`. The same design is described in patent US11234023B2.
- HolyRoses (MIT) and [bcdec](https://github.com/iOrange/bcdec) by Sergii "iOrange" Kudlai: the BC6H reconstruction and field layouts. See `THIRD_PARTY_NOTICES.md`.
- Xbox2Windows (R0Y00 and contributors, MIT): the BC2 reconstruction and its constants, as Darner adapted them. See `THIRD_PARTY_NOTICES.md`.
- larp and Darner: the `bcpack-tables.bin` layout this crate reads, and Darner's GDK cases it was checked against. The speed-ups here were first tried on a rewrite of larp's decoder, then written anew on bcpack-rs' code.
- Credited by bcpack-rs for the format research:
  - holdmysocks, walkthestars, TrinitronClient and contributors, format notes: RDS5/ETPF container, chunk table, Gfx10 layouts, BCPack header observations.
  - Xbox2Windows (R0Y00) and MarlomMedeiros' corpus-wide BCPack measurements (bcpack-rs issue #15): fixed 8-byte rounds, demand-driven refills, the 2/3-byte length flag, lane-dependent constant models.
  - Kam471: per-codec chunk counts and size statistics across all pools.
