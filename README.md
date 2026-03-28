# rescuedisk

High-performance data recovery for macOS made with Claude
Includes a dedicated JPEG repair tool for restoring damaged recovered photos.

## Tools

| Binary | Purpose |
|---|---|
| `rescuedisk` | Recover deleted/lost files from any block device or disk image |
| `jpeg_repair` | Repair structurally damaged JPEG files after recovery |

---

## Compatible devices

The tool works on **any block device macOS exposes as `/dev/rdiskN`** — it has no
knowledge of the underlying hardware, only of filesystems and byte patterns.

| Device | Notes |
|---|---|
| SD card, microSD | Primary use case |
| USB flash drive | Works identically |
| External HDD / SSD | Works — tool blocks `disk0` (system disk) as a safety guard |
| CF, XQD, CFexpress | Any card reader that presents as a block device |
| Memory Stick, M2, xD | Same |
| iPhone / Android | Export a disk image first via `ideviceimager` or `dd`, then pass the `.img` |
| Drone / camera storage | If it mounts as a drive, yes. Soldered NAND requires a chip-off reader first |
| Disk image files | `.img`, `.dd`, `.raw` — pass directly, no `sudo` needed |

---

## Supported filesystems

| Filesystem | Directory scan | Raw carve fallback |
|---|---|---|
| FAT12 / FAT16 / FAT32 | Yes — full tree, live + deleted entries | Yes |
| exFAT | Yes — live (0x85) + deleted (0x05) entries | Yes |
| HFS+ | Yes — catalog B-Tree leaf nodes | Yes |
| APFS | No | Yes — finds files by signature |
| NTFS | No | Yes — finds files by signature |
| ext4 | No | Yes — finds files by signature |

On unsupported filesystems the directory scanner is skipped and only the raw
carver runs. Files are still found by their magic bytes but original filenames
and folder structure are not recovered.

---

## Supported file types (built-in)

The tool ships with photo and video support out of the box. See
[Extending](#extending-to-other-file-types) below to add any other type.

**Photos:** JPG, PNG, GIF, BMP, HEIC/HEIF  
**Video:** MP4, MOV, AVI, MKV, 3GP, M4V  
**RAW:** CR2, CR3, NEF, ARW, ORF, RW2, DNG, RAF

---

## Extending to other file types

The codebase has two extension points. Adding a new file type takes less than
five lines of code in each.

### 1. Filesystem scanner — `src/types.rs`

Add the extension to `MEDIA_EXTENSIONS` so the FAT/exFAT/HFS+ directory
scanners collect it when walking live and deleted directory entries:

```rust
pub const MEDIA_EXTENSIONS: &[&str] = &[
    // existing types …
    "pdf", "docx", "mp3", "wav", "zip",   // ← add here
];
```

This covers files whose directory entry is still intact. No magic bytes needed —
the extension alone is sufficient.

### 2. Raw carver — `src/carver.rs`

Add an entry to `SIGNATURES` so the carver can find files by their magic bytes
even when no directory entry exists:

```rust
const SIGS: &[Sig] = &[
    // existing signatures …

    // PDF — "%PDF-"
    Sig { magic: b"%PDF-",           ext: "pdf",  max: 500 << 20 },
    // MP3 — ID3 tag or raw sync word
    Sig { magic: b"ID3",             ext: "mp3",  max: 300 << 20 },
    // ZIP (also DOCX, XLSX, PPTX, EPUB — all ZIP-based)
    Sig { magic: b"PK\x03\x04",      ext: "zip",  max: 500 << 20 },
    // SQLite
    Sig { magic: b"SQLite format 3", ext: "sqlite", max: 2 << 30 },
    // WAV
    Sig { magic: b"RIFF",            ext: "wav",  max: 300 << 20 },
];
```

`max` is the largest plausible file size in bytes — used to cap the search
window for formats without a reliable end marker.

> **Note on plain text files** (`.txt`, `.csv`, `.json`, `.py` etc.): these have
> no magic bytes and no reliable end marker, so the carver cannot find them.
> They can only be recovered via the filesystem scanner if the directory entry
> is still intact. Once deleted with the FAT chain zeroed, the content is not
> recoverable without exact cluster boundary knowledge.

---

## Requirements

- macOS (uses `F_NOCACHE` fcntl and IOKit ioctl for block size)
- Rust toolchain — install once:
  ```bash
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
  ```

## Build

```bash
chmod +x build.sh
./build.sh
```

Produces two binaries:

```
target/release/rescuedisk
target/release/jpeg_repair
```

---

## rescuedisk

### Usage

```bash
# List available disks
./target/release/rescuedisk --list

# Full recovery — recommended (needs sudo for raw device access)
sudo ./target/release/rescuedisk /dev/rdisk4 -o ~/Desktop/recovered

# From a disk image (no sudo needed)
./target/release/rescuedisk sdcard.img -o ./recovered

# Skip deep carving — faster, directory metadata only
sudo ./target/release/rescuedisk /dev/rdisk4 --no-carve

# Skip filesystem scan — carve only
sudo ./target/release/rescuedisk /dev/rdisk4 --carve-only
```

### Recovery pipeline

1. Open `/dev/rdiskN` with `O_NONBLOCK` + `F_NOCACHE` (bypasses page cache)
2. Parse MBR / GPT partition table
3. Per partition — filesystem scanners (live **and** deleted entries):
   - FAT12 / FAT16 / FAT32 — walks full directory tree, follows cluster chains
   - exFAT — handles live (0x85) and deleted (0x05) File entries
   - HFS+ — scans catalog B-Tree leaf nodes
4. Parallel SIMD file carver (`rayon` + `memchr` AVX2/NEON)
   - 64 MB chunks distributed across all CPU cores
   - 4 MB overlap window catches files straddling chunk boundaries
   - Absolute-offset dedup prevents double-counting
5. MD5 deduplication (highest-confidence copy wins)
6. Output written to `output_dir/recovered_YYYYMMDD_HHMMSS/source/ext/filename`

### Output layout

```
recovered_20240315_142035/
  FAT32/
    jpg/   IMG_0001_0000.jpg  …
    mp4/   VID_0001_0000.mp4  …
  exFAT/
    heic/  …
  Carve/
    jpg/   carved_00000001a000.jpg  …
```

---

## jpeg_repair

Repairs structurally damaged JPEG files produced by recovery. Handles the most
common failure modes caused by partial writes, truncated cluster chains, and
carver boundary artifacts.

### Repair modes

| Repair | What it fixes |
|---|---|
| `stripped_leading_garbage` | Non-JPEG bytes before the `FFD8` SOI marker (FS metadata artifacts) |
| `prepended_SOI` | Missing `FFD8` start-of-image marker with otherwise intact structure |
| `truncated_at_last_valid_RST` | File cut mid-scan; walks restart markers `FFD0`–`FFD7` to find the last complete MCU row, truncates there — produces a shorter but fully viewable image |
| `appended_EOI` | Missing `FFD9` end-of-image marker (most common issue) |
| `stripped_garbage_tail` | Non-JPEG bytes after the real scan data end |

> **What can't be fixed:** sectors that were physically overwritten with new data
> before recovery. If the pixel bytes are gone, no software can reconstruct them.

### Usage

```bash
# Repair a whole folder of JPEGs (e.g. straight from rescuedisk output)
./target/release/jpeg_repair ~/Desktop/recovered/FAT32/jpg/  ~/Desktop/fixed/

# Repair a single file
./target/release/jpeg_repair damaged.jpg ./fixed/
```

### Output layout

```
fixed/
  good/         — files that were already valid (copied unchanged)
  repaired/     — successfully repaired files
  unfixable/    — files that couldn't be repaired (originals preserved)
  report.txt    — per-file log: filename | status | repairs applied
```

### Recommended workflow

```bash
# 1. Recover from card
sudo ./target/release/rescuedisk /dev/rdisk4 -o ~/Desktop/recovered

# 2. Repair all recovered JPEGs in one pass
./target/release/jpeg_repair ~/Desktop/recovered/ ~/Desktop/fixed/

# 3. Check the report
cat ~/Desktop/fixed/report.txt
```
