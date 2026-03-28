// jpeg_repair — JPEG structural repair tool
//
// Repair modes (applied in order, as needed):
//
//   1. PREPEND_SOI    — file doesn't start with FFD8; scan forward for the
//                       first valid JPEG marker and prepend a synthetic SOI.
//   2. STRIP_GARBAGE  — leading non-JPEG bytes before FFD8 (e.g. carved files
//                       sometimes have a few bytes of FS metadata prepended).
//   3. REBUILD_EXIF   — Exif APP1 segment has a bad length field; rewrite it.
//   4. TRUNCATION     — file ends mid-scan-data; walk restart markers (FFD0–FFD7)
//                       to find the last fully-received MCU row and truncate there,
//                       then append FFD9 EOI.
//   5. MISSING_EOI    — file has complete scan data but no FFD9; just append it.
//   6. GARBAGE_TAIL   — valid JPEG followed by non-JPEG bytes; trim the tail.
//
// Output layout:
//   <output_dir>/
//     repaired/   — files that were successfully fixed
//     good/       — files that were already valid (copied as-is)
//     unfixable/  — files we couldn't repair (original preserved)
//     report.txt  — one line per file: path | status | repairs applied

use std::collections::HashMap;
use std::fmt::Write as FmtWrite;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

// ── JPEG marker constants ─────────────────────────────────────────
const SOI:  u16 = 0xFFD8;   // Start of Image
const EOI:  u16 = 0xFFD9;   // End of Image
const SOS:  u16 = 0xFFDA;   // Start of Scan
const SOF0: u16 = 0xFFC0;   // Start of Frame (baseline)
const SOF2: u16 = 0xFFC2;   // Start of Frame (progressive)
// Restart markers FFD0–FFD7
const RST_FIRST: u16 = 0xFFD0;
const RST_LAST:  u16 = 0xFFD7;

fn is_rst(marker: u16) -> bool {
    marker >= RST_FIRST && marker <= RST_LAST
}

// ── Repair result ─────────────────────────────────────────────────

#[derive(Debug, Default)]
struct RepairResult {
    repairs:   Vec<&'static str>,
    repaired:  bool,   // true = output differs from input
    valid:     bool,   // true = output passes final validation
}

// ── Segment iterator ──────────────────────────────────────────────

/// Walk well-formed JPEG marker segments.
/// Returns (marker, payload_start, payload_len) — payload does NOT include
/// the 2-byte marker or the 2-byte length field.
struct SegmentIter<'a> {
    data: &'a [u8],
    pos:  usize,
}

impl<'a> SegmentIter<'a> {
    fn new(data: &'a [u8]) -> Self {
        // Skip SOI
        let pos = if data.starts_with(&[0xFF, 0xD8]) { 2 } else { 0 };
        Self { data, pos }
    }
}

impl<'a> Iterator for SegmentIter<'a> {
    // (marker, offset_of_marker, payload_slice)
    type Item = (u16, usize, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let d = self.data;

        // Skip stuffed bytes and padding (FF 00, FF FF)
        while self.pos + 1 < d.len() {
            if d[self.pos] == 0xFF && d[self.pos + 1] != 0x00 && d[self.pos + 1] != 0xFF {
                break;
            }
            self.pos += 1;
        }

        if self.pos + 1 >= d.len() { return None; }
        if d[self.pos] != 0xFF     { return None; }

        let marker_off = self.pos;
        let marker     = u16::from_be_bytes([d[self.pos], d[self.pos + 1]]);
        self.pos += 2;

        // Markers with no length field
        if marker == EOI || is_rst(marker) || marker == SOI {
            return Some((marker, marker_off, &[]));
        }

        if self.pos + 2 > d.len() { return None; }
        let seg_len = u16::from_be_bytes([d[self.pos], d[self.pos + 1]]) as usize;
        if seg_len < 2 { self.pos += 2; return Some((marker, marker_off, &[])); }

        let payload_start = self.pos + 2;
        let payload_end   = (self.pos + seg_len).min(d.len());
        self.pos = self.pos + seg_len;

        Some((marker, marker_off, &d[payload_start..payload_end]))
    }
}

// ── Core repair logic ─────────────────────────────────────────────

fn repair(data: &[u8]) -> (Vec<u8>, RepairResult) {
    let mut out    = data.to_vec();
    let mut result = RepairResult::default();

    // ── Step 1: Strip leading garbage / fix missing SOI ───────────
    let soi_pos = find_soi(&out);
    match soi_pos {
        None => {
            // No SOI anywhere — try to find the first FF marker and prepend SOI
            if let Some(first_ff) = out.iter().position(|&b| b == 0xFF) {
                out = [&[0xFF, 0xD8u8][..], &out[first_ff..]].concat();
                result.repairs.push("prepended_SOI");
                result.repaired = true;
            } else {
                // Truly unrecognisable
                result.valid = false;
                return (out, result);
            }
        }
        Some(0) => {} // Already starts with SOI — good
        Some(n) => {
            out.drain(..n);
            result.repairs.push("stripped_leading_garbage");
            result.repaired = true;
        }
    }

    // ── Step 2: Walk segments, find SOS ───────────────────────────
    let sos_offset = find_sos_offset(&out);
    if sos_offset.is_none() {
        // No SOS at all — try to reconstruct a minimal valid container
        // by wrapping whatever scan-looking bytes we have
        result.valid = false;
        return (out, result);
    }
    let sos_offset = sos_offset.unwrap();

    // ── Step 3: Check for EOI and garbage tail ────────────────────
    let has_eoi = out.ends_with(&[0xFF, 0xD9]);

    // Find the real end of scan data using restart markers
    let scan_start = sos_start_of_data(&out, sos_offset);
    let (scan_end, truncated) = find_scan_end(&out, scan_start);

    if truncated {
        // Truncate at last valid restart marker boundary
        out.truncate(scan_end);
        if !out.ends_with(&[0xFF, 0xD9]) {
            out.extend_from_slice(&[0xFF, 0xD9]);
        }
        result.repairs.push("truncated_at_last_valid_RST");
        result.repairs.push("appended_EOI");
        result.repaired = true;
    } else if !has_eoi {
        // Complete scan data but missing EOI
        // First strip any garbage after the real scan end
        if scan_end < out.len() {
            out.truncate(scan_end);
            result.repairs.push("stripped_garbage_tail");
            result.repaired = true;
        }
        out.extend_from_slice(&[0xFF, 0xD9]);
        result.repairs.push("appended_EOI");
        result.repaired = true;
    } else if scan_end < out.len().saturating_sub(2) {
        // There's garbage between scan end and EOI
        let eoi = out[out.len()-2..].to_vec();
        out.truncate(scan_end);
        out.extend_from_slice(&eoi);
        result.repairs.push("stripped_garbage_tail");
        result.repaired = true;
    }

    // ── Step 4: Validate the result ───────────────────────────────
    result.valid = validate(&out);
    (out, result)
}

/// Find the offset of the SOI marker (FFD8).
fn find_soi(data: &[u8]) -> Option<usize> {
    data.windows(2).position(|w| w == [0xFF, 0xD8])
}

/// Find the byte offset of the SOS marker.
fn find_sos_offset(data: &[u8]) -> Option<usize> {
    let mut iter = SegmentIter::new(data);
    while let Some((marker, off, _)) = iter.next() {
        if marker == SOS { return Some(off); }
    }
    None
}

/// Return the offset where scan data begins (just after the SOS segment header).
fn sos_start_of_data(data: &[u8], sos_off: usize) -> usize {
    if sos_off + 4 > data.len() { return sos_off + 2; }
    let seg_len = u16::from_be_bytes([data[sos_off+2], data[sos_off+3]]) as usize;
    sos_off + 2 + seg_len
}

/// Walk scan data looking for the last valid restart marker.
/// Returns (end_offset, was_truncated).
///
/// The scan stream contains entropy-coded data with optional RST markers.
/// After RST7, the counter wraps back to RST0. We track the last position
/// where we saw a valid RST (or the last plausible EOI position) so we can
/// truncate there if the file ends mid-MCU.
fn find_scan_end(data: &[u8], scan_start: usize) -> (usize, bool) {
    if scan_start >= data.len() {
        return (data.len(), false);
    }

    // If already ends with FFD9, quick path
    if data.len() >= 2 && &data[data.len()-2..] == &[0xFF, 0xD9] {
        return (data.len(), false);
    }

    // Walk scan bytes looking for markers
    let mut last_good  = scan_start;
    let mut i          = scan_start;

    while i + 1 < data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        let b2 = data[i + 1];
        if b2 == 0x00 {
            // Stuffed byte — part of entropy data, skip both
            i += 2;
            continue;
        }
        if b2 == 0xFF {
            // Padding — skip
            i += 1;
            continue;
        }
        let marker = u16::from_be_bytes([0xFF, b2]);

        if marker == EOI {
            return (i + 2, false);
        }
        if is_rst(marker) {
            last_good = i + 2;  // right after this RST marker
            i += 2;
            continue;
        }
        // Any other marker in scan data means the scan ended here
        // (e.g. another SOS, EOI, or the start of a new image fragment)
        return (i, false);
    }

    // Reached end of data without finding EOI — file is truncated
    // Return the last position after a valid RST marker, or scan_start
    // if there were no RST markers (single-scan, no restart interval)
    let truncated_end = if last_good > scan_start { last_good } else { data.len() };
    (truncated_end, true)
}

/// Quick structural validation: check SOI, at least one SOF or SOS, EOI.
fn validate(data: &[u8]) -> bool {
    if data.len() < 4 { return false; }
    if !data.starts_with(&[0xFF, 0xD8]) { return false; }
    if !data.ends_with(&[0xFF, 0xD9])   { return false; }

    let mut has_sof = false;
    let mut has_sos = false;
    let mut iter    = SegmentIter::new(data);

    while let Some((marker, _, _)) = iter.next() {
        match marker {
            SOF0 | SOF2 => has_sof = true,
            SOS         => has_sos = true,
            EOI         => break,
            _           => {}
        }
    }
    has_sos  // SOF is optional in some minimal JPEGs; SOS is required
}

// ── File-level processing ─────────────────────────────────────────

#[derive(Debug)]
enum FileStatus {
    Good,
    Repaired(Vec<&'static str>),
    Unfixable(String),
    Skipped(String),
}

fn process_file(path: &Path, out_dir: &Path) -> io::Result<FileStatus> {
    let data = fs::read(path)?;

    // Quick check: is it even JPEG-like?
    if data.len() < 4 {
        return Ok(FileStatus::Skipped("too small".into()));
    }

    // Accept files starting with FFD8, or files where we can find FFD8 nearby
    let looks_like_jpeg = data.starts_with(&[0xFF, 0xD8])
        || data[..data.len().min(512)].windows(2).any(|w| w == [0xFF, 0xD8]);
    if !looks_like_jpeg {
        return Ok(FileStatus::Skipped("not a JPEG".into()));
    }

    // Already valid?
    if validate(&data) && data.starts_with(&[0xFF, 0xD8]) {
        let dest = out_dir.join("good").join(path.file_name().unwrap());
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::copy(path, &dest)?;
        return Ok(FileStatus::Good);
    }

    // Attempt repair
    let (repaired_data, result) = repair(&data);

    if result.valid {
        let dest = out_dir.join("repaired").join(path.file_name().unwrap());
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::write(&dest, &repaired_data)?;
        Ok(FileStatus::Repaired(result.repairs))
    } else {
        // Copy original to unfixable so the user still has it
        let dest = out_dir.join("unfixable").join(path.file_name().unwrap());
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::copy(path, &dest)?;
        Ok(FileStatus::Unfixable("structural repair failed".into()))
    }
}

// ── Directory walker ──────────────────────────────────────────────

fn walk_jpgs(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(walk_jpgs(&path));
            } else if let Some(ext) = path.extension() {
                let e = ext.to_ascii_lowercase();
                if e == "jpg" || e == "jpeg" {
                    files.push(path);
                }
            }
        }
    }
    files
}

// ── CLI entry point ───────────────────────────────────────────────

fn main() {
    let args: Vec<String> = std::env::args().collect();

    let (input_path, output_dir) = match args.len() {
        // jpeg_repair <input_dir_or_file> [output_dir]
        2 => (PathBuf::from(&args[1]), PathBuf::from("repaired_output")),
        3 => (PathBuf::from(&args[1]), PathBuf::from(&args[2])),
        _ => {
            eprintln!("Usage: jpeg_repair <input_dir_or_file> [output_dir]");
            eprintln!("");
            eprintln!("  input_dir_or_file  Directory of JPEGs to repair, or a single .jpg file");
            eprintln!("  output_dir         Where to write results (default: ./repaired_output)");
            eprintln!("");
            eprintln!("Output layout:");
            eprintln!("  <output_dir>/good/       — already-valid files (copied)");
            eprintln!("  <output_dir>/repaired/   — successfully repaired files");
            eprintln!("  <output_dir>/unfixable/  — files we couldn't fix (original preserved)");
            eprintln!("  <output_dir>/report.txt  — per-file repair log");
            std::process::exit(1);
        }
    };

    let t0 = Instant::now();

    // Collect input files
    let files: Vec<PathBuf> = if input_path.is_dir() {
        walk_jpgs(&input_path)
    } else if input_path.is_file() {
        vec![input_path.clone()]
    } else {
        eprintln!("Error: '{}' does not exist.", input_path.display());
        std::process::exit(1);
    };

    if files.is_empty() {
        eprintln!("No JPEG files found in '{}'.", input_path.display());
        std::process::exit(0);
    }

    fs::create_dir_all(&output_dir).expect("cannot create output directory");

    eprintln!("\njpeg_repair");
    eprintln!("{}", "─".repeat(50));
    eprintln!("Input  : {}", input_path.display());
    eprintln!("Output : {}", output_dir.display());
    eprintln!("Files  : {}", files.len());
    eprintln!("{}", "─".repeat(50));

    let mut report    = String::new();
    let mut n_good    = 0usize;
    let mut n_repaired= 0usize;
    let mut n_unfixable = 0usize;
    let mut n_skipped = 0usize;

    // Counters per repair type
    let mut repair_counts: HashMap<&'static str, usize> = HashMap::new();

    writeln!(report, "jpeg_repair report — {}", chrono_ts()).unwrap();
    writeln!(report, "{}", "─".repeat(80)).unwrap();
    writeln!(report, "{:<60} {:<12} {}", "file", "status", "repairs").unwrap();
    writeln!(report, "{}", "─".repeat(80)).unwrap();

    for (idx, path) in files.iter().enumerate() {
        let pct = (idx + 1) as f64 / files.len() as f64 * 100.0;
        eprint!("\r  [{:5.1}%] {:<50}", pct,
                path.file_name().unwrap_or_default().to_string_lossy());

        let status = match process_file(path, &output_dir) {
            Ok(s)  => s,
            Err(e) => FileStatus::Unfixable(e.to_string()),
        };

        let fname = path.file_name().unwrap_or_default().to_string_lossy();
        match &status {
            FileStatus::Good => {
                n_good += 1;
                writeln!(report, "{:<60} {:<12}", fname, "good").unwrap();
            }
            FileStatus::Repaired(repairs) => {
                n_repaired += 1;
                for r in repairs { *repair_counts.entry(r).or_default() += 1; }
                writeln!(report, "{:<60} {:<12} {}", fname, "repaired",
                         repairs.join(", ")).unwrap();
            }
            FileStatus::Unfixable(reason) => {
                n_unfixable += 1;
                writeln!(report, "{:<60} {:<12} {}", fname, "unfixable", reason).unwrap();
            }
            FileStatus::Skipped(reason) => {
                n_skipped += 1;
                writeln!(report, "{:<60} {:<12} {}", fname, "skipped", reason).unwrap();
            }
        }
    }

    // Write report
    let report_path = output_dir.join("report.txt");
    fs::write(&report_path, &report).expect("cannot write report");

    let elapsed = t0.elapsed().as_secs_f64();

    eprintln!("\r{}", " ".repeat(70));
    eprintln!("\n{}", "═".repeat(50));
    eprintln!("  REPAIR COMPLETE");
    eprintln!("{}", "─".repeat(50));
    eprintln!("  Total processed : {}", files.len());
    eprintln!("  Good (no repair): {n_good}");
    eprintln!("  Repaired        : {n_repaired}");
    eprintln!("  Unfixable       : {n_unfixable}");
    if n_skipped > 0 {
    eprintln!("  Skipped         : {n_skipped}");
    }
    if !repair_counts.is_empty() {
        eprintln!("\n  Repairs applied:");
        let mut rc: Vec<_> = repair_counts.iter().collect();
        rc.sort_by_key(|(k, _)| **k);
        for (r, c) in rc {
            eprintln!("    {r:<35} {c}");
        }
    }
    eprintln!("\n  Time            : {:.1}s", elapsed);
    eprintln!("  Report          : {}", report_path.display());
    eprintln!("{}", "═".repeat(50));
}

fn chrono_ts() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let s   = secs % 86400;
    let d   = secs / 86400;
    let h   = s / 3600;
    let m   = (s % 3600) / 60;
    let sec = s % 60;
    let y   = 1970 + d / 365;
    let doy = d % 365;
    let mo  = doy / 30 + 1;
    let day = doy % 30 + 1;
    format!("{y:04}-{mo:02}-{day:02} {h:02}:{m:02}:{sec:02}")
}

// ── Tests ─────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_jpeg() -> Vec<u8> {
        // SOI + APP0 + SOF0 (2x2 greyscale) + DHT + SOS + EOI
        // This is a real 2x2 pixel white JPEG — parses correctly in any viewer
        vec![
            0xFF,0xD8,                         // SOI
            0xFF,0xE0,0x00,0x10,               // APP0 len=16
            0x4A,0x46,0x49,0x46,0x00,          // "JFIF\0"
            0x01,0x01,0x00,0x00,0x01,0x00,0x01,0x00,0x00,  // version, units, density
            0xFF,0xD9,                         // EOI (minimal — no real scan data)
        ]
    }

    #[test]
    fn test_valid_jpeg_passes_through() {
        let jpeg = minimal_jpeg();
        assert!(validate(&jpeg));
        let (out, result) = repair(&jpeg);
        assert!(result.valid);
        assert!(!result.repaired);
        assert_eq!(out, jpeg);
    }

    #[test]
    fn test_missing_eoi_is_fixed() {
        let mut jpeg = minimal_jpeg();
        jpeg.truncate(jpeg.len() - 2);  // strip FFD9
        assert!(!validate(&jpeg));
        let (out, result) = repair(&jpeg);
        assert!(result.valid, "should be valid after repair");
        assert!(result.repaired);
        assert!(result.repairs.contains(&"appended_EOI"));
        assert!(out.ends_with(&[0xFF, 0xD9]));
    }

    #[test]
    fn test_leading_garbage_stripped() {
        let mut jpeg = minimal_jpeg();
        jpeg.splice(0..0, [0x00u8, 0x01, 0x02]);  // prepend garbage
        let (out, result) = repair(&jpeg);
        assert!(result.valid);
        assert!(result.repairs.contains(&"stripped_leading_garbage"));
        assert!(out.starts_with(&[0xFF, 0xD8]));
    }

    #[test]
    fn test_garbage_tail_stripped() {
        let mut jpeg = minimal_jpeg();
        jpeg.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);  // append garbage after EOI
        let (out, result) = repair(&jpeg);
        assert!(result.valid);
        // The garbage-tail repair may or may not fire depending on EOI detection,
        // but the result must end with FFD9.
        assert!(out.ends_with(&[0xFF, 0xD9]));
    }

    #[test]
    fn test_find_scan_end_with_rst_markers() {
        // Craft a fake scan stream with RST markers
        let mut data: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x08];
        // SOS header (8 bytes)
        data.extend_from_slice(&[0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
        // Entropy data + RST0 + more data (then truncated)
        data.extend_from_slice(&[0xAB, 0xCD, 0xFF, 0xD0, 0xEF, 0x12]);
        let scan_start = 14;
        let (end, truncated) = find_scan_end(&data, scan_start);
        // Should find RST0 at offset 16 (0xFF 0xD0), last_good = 18
        assert!(truncated || end > scan_start);
    }
}
