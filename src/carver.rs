// carver.rs — Parallel SIMD file carver
//
// Strategy:
//   1. Divide the partition into N chunks (one per CPU core via rayon).
//   2. Each chunk overlaps the previous by OVERLAP bytes so files straddling
//      a boundary are found exactly once.
//   3. Within each chunk, memchr::memmem::find_iter() performs SIMD-accelerated
//      (AVX2 / SSE4.2 / NEON) signature scanning
//   4. Found offsets are converted to absolute disk positions for deduplication.
//   5. A shared atomic counter drives the ETA progress line.

use crate::{device::RawDevice, progress::Progress, types::*};
use memchr::memmem;
use rayon::prelude::*;
use std::sync::{Arc, Mutex};

// ── Signature table ──────────────────────────────────────────────
struct Sig {
    magic: &'static [u8],
    ext:   &'static str,
    max:   usize,       // max plausible file size in bytes
}

const SIGS: &[Sig] = &[
    Sig { magic: b"\xff\xd8\xff",             ext: "jpg",  max: 50  << 20 },
    Sig { magic: b"\x89PNG\r\n\x1a\n",        ext: "png",  max: 50  << 20 },
    Sig { magic: b"GIF89a",                   ext: "gif",  max: 20  << 20 },
    Sig { magic: b"GIF87a",                   ext: "gif",  max: 20  << 20 },
    Sig { magic: b"BM",                       ext: "bmp",  max: 100 << 20 },
    Sig { magic: b"\x00\x00\x00\x18ftypheic", ext: "heic", max: 50  << 20 },
    Sig { magic: b"\x00\x00\x00\x18ftypmif1", ext: "heic", max: 50  << 20 },
    Sig { magic: b"\x00\x00\x00\x18ftypisom", ext: "mp4",  max: 4   << 30 },
    Sig { magic: b"\x00\x00\x00\x20ftypisom", ext: "mp4",  max: 4   << 30 },
    Sig { magic: b"\x00\x00\x00\x18ftypmp42", ext: "mp4",  max: 4   << 30 },
    Sig { magic: b"\x00\x00\x00\x14ftypqt  ", ext: "mov",  max: 4   << 30 },
    Sig { magic: b"RIFF",                     ext: "avi",  max: 4   << 30 },
    Sig { magic: b"II\x2a\x00\x10\x00\x00\x00CR", ext: "cr2", max: 100 << 20 },
    Sig { magic: b"MM\x00\x2a",               ext: "nef",  max: 100 << 20 },
    Sig { magic: b"II\x2a\x00\x08\x00\x00\x00", ext: "arw", max: 100 << 20 },
];

// ── Chunk sizing ─────────────────────────────────────────────────
const CHUNK:   usize = 64 * 1024 * 1024;   // 64 MB per chunk 
const OVERLAP: usize =  4 * 1024 * 1024;   // 4 MB overlap — covers any plausible header

pub struct FileCarver<'a> {
    dev:  &'a RawDevice,
    part: &'a PartitionInfo,
}

impl<'a> FileCarver<'a> {
    pub fn new(dev: &'a RawDevice, part: &'a PartitionInfo) -> Self {
        Self { dev, part }
    }

    pub fn recover(&self, progress: &Progress) -> Vec<RecoveredFile> {
        let start     = self.part.byte_start;
        let end       = start + self.part.byte_size;
        let total     = self.part.byte_size;

        // Build list of (chunk_offset, chunk_len, is_first) upfront so rayon
        // can schedule them freely across cores.
        let mut chunks: Vec<(u64, usize, bool)> = Vec::new();
        let mut off = start;
        let mut first = true;
        while off < end {
            let len = (CHUNK + OVERLAP).min((end - off) as usize);
            chunks.push((off, len, first));
            off  += CHUNK as u64;
            first = false;
        }

        // Shared dedup set: absolute disk offset → already emitted
        let seen: Arc<Mutex<std::collections::HashSet<u64>>> =
            Arc::new(Mutex::new(std::collections::HashSet::new()));

        // Spawn a background thread to print progress every 250 ms
        let prog_clone  = progress.clone();
        let total_bytes = total;
        let _ticker = std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(250));
                prog_clone.print("Carving");
                if prog_clone.elapsed_secs() > 0.0 {
                    let done = {
                        // Peek at bytes done via the atomic inside Progress
                        // (we can't access the field directly; print() handles it)
                        let _ = total_bytes; // suppress unused warning
                    };
                    let _ = done;
                }
            }
        });

        // Parallel carve — rayon distributes chunks across all CPU cores
        let all_results: Vec<Vec<RecoveredFile>> = chunks
            .par_iter()
            .map(|&(chunk_off, chunk_len, is_first)| {
                let data = match self.dev.read_chunk(chunk_off, chunk_len) {
                    Ok(d)  => d,
                    Err(_) => return vec![],
                };

                // The overlap prefix from the previous chunk duplicates data —
                // skip it when computing absolute offsets (except for the very
                // first chunk which has no prefix to skip).
                let skip = if is_first { 0 } else { OVERLAP };
                let results = carve_buffer(&data, chunk_off, skip, &seen);

                progress.add_bytes(chunk_len as u64);
                progress.add_found(results.len() as u64);
                results
            })
            .collect();

        progress.finish("Carving");

        all_results.into_iter().flatten().collect()
    }
}

/// Carve a single buffer, returning recovered files.
/// `base_offset`  = absolute disk offset of `data[0]`
/// `skip`         = how many leading bytes are overlap (already processed)
fn carve_buffer(
    data:        &[u8],
    base_offset: u64,
    skip:        usize,
    seen:        &Mutex<std::collections::HashSet<u64>>,
) -> Vec<RecoveredFile> {
    let mut results = Vec::new();
    let mut counter = 0u64;

    for sig in SIGS {
        // SIMD-accelerated multi-occurrence search over the entire chunk
        for pos in memmem::find_iter(data, sig.magic) {
            // Skip the overlap prefix — it was already carved by the previous chunk
            if pos < skip { continue; }

            // AVI needs the RIFF subtype check
            if sig.ext == "avi" {
                if pos + 12 > data.len() || &data[pos+8..pos+12] != b"AVI " {
                    continue;
                }
            }

            let abs_off = base_offset + pos as u64;

            // Deduplication: skip if another chunk already emitted this offset
            {
                let mut guard = seen.lock().unwrap();
                if !guard.insert(abs_off) { continue; }
            }

            let end = match sig.ext {
                "jpg"  => find_jpg_end(data, pos, sig.max),
                "png"  => find_png_end(data, pos, sig.max),
                "gif"  => find_gif_end(data, pos, sig.max),
                "avi"  => find_riff_end(data, pos),
                "mp4" | "mov" | "heic" => find_bmff_end(data, pos, sig.max),
                _      => Some((pos + sig.max).min(data.len())),
            };

            let end = match end {
                Some(e) if e > pos + 128 => e,
                _ => continue,
            };

            let file_data = data[pos..end].to_vec();
            let md5 = md5::compute(&file_data).0;
            counter += 1;

            results.push(RecoveredFile {
                name:       format!("carved_{abs_off:012x}.{}", sig.ext),
                ext:        sig.ext.to_string(),
                size:       file_data.len(),
                data:       file_data,
                source:     Source::Carve,
                confidence: Confidence::Low,
                md5,
            });
        }
    }

    let _ = counter;
    results
}

// ── End-marker finders ───────────────────────────────────────────

fn find_jpg_end(data: &[u8], start: usize, max: usize) -> Option<usize> {
    let limit = (start + max).min(data.len());
    memmem::find(&data[start+2..limit], b"\xff\xd9")
        .map(|p| start + 2 + p + 2)
}

fn find_png_end(data: &[u8], start: usize, max: usize) -> Option<usize> {
    let limit = (start + max).min(data.len());
    memmem::find(&data[start..limit], b"IEND\xaeB`\x82")
        .map(|p| start + p + 8)
}

fn find_gif_end(data: &[u8], start: usize, max: usize) -> Option<usize> {
    let limit = (start + max).min(data.len());
    // GIF trailer is a single 0x3B byte preceded by a block terminator 0x00
    data[start..limit]
        .windows(2)
        .position(|w| w == b"\x00\x3b")
        .map(|p| start + p + 2)
}

fn find_riff_end(data: &[u8], start: usize) -> Option<usize> {
    if start + 8 > data.len() { return None; }
    let sz = u32::from_le_bytes(data[start+4..start+8].try_into().unwrap()) as usize;
    let end = start + 8 + sz;
    if end <= data.len() { Some(end) } else { None }
}

fn find_bmff_end(data: &[u8], start: usize, max: usize) -> Option<usize> {
    let limit = (start + max).min(data.len());
    let mut pos = start;
    while pos + 8 <= limit {
        let bsz = u32::from_be_bytes(data[pos..pos+4].try_into().unwrap()) as u64;
        if bsz == 0 { return Some(limit); }
        let bsz = if bsz == 1 {
            if pos + 16 > limit { return None; }
            u64::from_be_bytes(data[pos+8..pos+16].try_into().unwrap())
        } else {
            bsz
        };
        if bsz < 8 { return if pos > start + 1024 { Some(pos) } else { None }; }
        let next = pos + bsz as usize;
        if next > limit { return if pos > start + 1024 { Some(pos) } else { None }; }
        pos = next;
    }
    if pos > start + 1024 { Some(pos) } else { None }
}
