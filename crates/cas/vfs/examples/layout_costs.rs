//! What reads and edits of one large file cost under several profiles, in
//! blocks and bytes.
//!
//! Stores a 256 MiB file in memory under each profile and counts what the
//! store is asked for: a sequential read in 32 pieces, 1000 random 4 KiB
//! reads, and a 16-byte overwrite near each end. Nothing is cached between
//! calls, so every read fetches its index nodes again: these are the costs
//! of cold reads. Counts are exact for the layout; time and network cost
//! are not measured here.
//!
//! ```sh
//! cargo run --release -p covalence-cas-vfs --example layout_costs
//! ```

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, Put, ready};
use covalence_cas_vfs::{Error, Profile, file};
use covalence_lib_cid::Cid;
use covalence_lib_data::Bytes;

const SIZE: usize = 256 << 20;
const MIB: f64 = (1 << 20) as f64;

/// A store that counts the blocks and bytes read, and those newly written.
#[derive(Default)]
struct Counting {
    cas: MemoryCas,
    counts: [AtomicU64; 4],
}

impl Counting {
    /// Blocks read, bytes read, blocks written and bytes written since the
    /// last call.
    fn take(&self) -> [u64; 4] {
        [0, 1, 2, 3].map(|i| self.counts[i].swap(0, Relaxed))
    }
}

impl Get for Counting {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, CasError> {
        let bytes = self.cas.get_unchecked(key)?;
        if let Some(bytes) = &bytes {
            self.counts[0].fetch_add(1, Relaxed);
            self.counts[1].fetch_add(bytes.len() as u64, Relaxed);
        }
        Ok(bytes)
    }
}

impl AsyncGet for Counting {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for Counting {
    fn put(&self, bytes: Bytes) -> Result<Cid, CasError> {
        let (before, len) = (self.cas.len(), bytes.len() as u64);
        let key = self.cas.put(bytes)?;
        if self.cas.len() > before {
            self.counts[2].fetch_add(1, Relaxed);
            self.counts[3].fetch_add(len, Relaxed);
        }
        Ok(key)
    }
}

impl AsyncPut for Counting {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for Counting {}

fn main() -> Result<(), Error> {
    let data: Vec<u8> = (0u32..).flat_map(u32::to_be_bytes).take(SIZE).collect();
    println!(
        "| profile | chunk | fan-out | height | blocks stored | index bytes | sequential read, 32 × 8 MiB | random 4 KiB read | 16-byte overwrite |"
    );
    println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
    for (chunk_bits, fanout_bits) in [(20, 10), (18, 10), (16, 10), (16, 7), (12, 10), (12, 7)] {
        let profile = Profile::new(chunk_bits, fanout_bits)?;
        let cas = Counting::default();
        let content = file::store(&cas, profile, &data)?;
        let [.., blocks, written] = cas.take();

        // The sequential fixture: the whole file in 32 reads of 8 MiB.
        for piece in 0..32u64 {
            let read = file::read(&cas, profile, content, piece << 23, 8 << 20)?;
            assert_eq!(read.len(), 8 << 20);
        }
        let [_, sequential, ..] = cas.take();

        // 1000 reads of 4 KiB at offsets from a fixed linear congruence.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..1000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let offset = (state >> 16) % (SIZE as u64 - 4096);
            let read = file::read(&cas, profile, content, offset, 4096)?;
            assert_eq!(read, &data[offset as usize..offset as usize + 4096]);
        }
        let [random_blocks, random, ..] = cas.take();

        // 16 bytes overwritten near the start, then near the end.
        let near_start = file::overwrite(&cas, profile, content, 100, &[0xee; 16])?;
        let [.., start_blocks, start] = cas.take();
        file::overwrite(&cas, profile, near_start, SIZE as u64 - 100, &[0xee; 16])?;
        let [.., end_blocks, end] = cas.take();
        assert_eq!((start_blocks, start), (end_blocks, end));

        println!(
            "| `c{chunk_bits}.f{fanout_bits}` | {} KiB | {} | {} | {blocks} | {} | {:.2} MiB | {:.1} blocks, {:.1} KiB ({:.0}×) | {start_blocks} blocks, {:.1} KiB |",
            profile.chunk_size() >> 10,
            profile.fanout(),
            start_blocks - 1,
            written - SIZE as u64,
            sequential as f64 / MIB,
            random_blocks as f64 / 1000.0,
            random as f64 / 1000.0 / 1024.0,
            random as f64 / 1000.0 / 4096.0,
            start as f64 / 1024.0,
        );
    }
    Ok(())
}
