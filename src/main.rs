// main.rs — SDRecover Rust edition
//
// Full-spectrum SD card photo/video recovery for macOS.
// Pipeline:
//   1. Open raw device with F_NOCACHE to bypass page cache
//   2. Parse MBR / GPT partition map
//   3. Per partition: FAT12/16/32, exFAT, HFS+ directory scanners
//   4. Parallel SIMD file carver (rayon + memchr AVX2/NEON)
//   5. MD5 deduplication
//   6. Write organised output

mod carver;
mod device;
mod fs;
mod partition;
mod progress;
mod types;
mod writer;

use carver::FileCarver;
use clap::Parser;
use device::RawDevice;
use fs::{exfat::ExFatRecovery, fat::FatRecovery, hfsplus::HfsPlusRecovery};
use progress::Progress;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use types::RecoveredFile;
use writer::{deduplicate, write_results};

#[derive(Parser)]
#[command(
    name    = "rescuedisk",
    about   = "High-performance data recovery for macOS",
    long_about = None,
)]
struct Cli {
    /// Raw device or image file (e.g. /dev/rdisk4 or sdcard.img)
    device: Option<String>,

    /// Output directory
    #[arg(short, long, default_value = "./recovered")]
    output: PathBuf,

    /// List available disks and exit
    #[arg(short, long)]
    list: bool,

    /// Skip raw file carving (faster — metadata/directory scan only)
    #[arg(long)]
    no_carve: bool,

    /// Skip filesystem scans — carve only
    #[arg(long)]
    carve_only: bool,
}

fn main() {
    let cli = Cli::parse();

    if cli.list {
        list_devices();
        return;
    }

    let device_path = match &cli.device {
        Some(p) => p.clone(),
        None    => { eprintln!("Error: no device specified. Use --list to see options."); std::process::exit(1); }
    };

    if device_path.contains("disk0") {
        eprintln!("Refusing to touch the system disk (disk0).");
        std::process::exit(1);
    }

    let ts = chrono_ts();
    let output_dir = cli.output.join(format!("recovered_{ts}"));
    std::fs::create_dir_all(&output_dir).expect("cannot create output directory");

    let run_start = std::time::Instant::now();

    eprintln!("\nSDRecover — Rust edition");
    eprintln!("{}", "─".repeat(50));
    eprintln!("Device  : {device_path}");
    eprintln!("Output  : {}", output_dir.display());
    eprintln!("Threads : {} (rayon default)", rayon::current_num_threads());
    eprintln!("{}", "─".repeat(50));

    let is_dev = device_path.starts_with("/dev/");
    if is_dev { unmount(&device_path); }

    let dev = match RawDevice::open(&device_path) {
        Ok(d)  => d,
        Err(e) => {
            eprintln!("Cannot open device: {e}");
            eprintln!("Hint: try running with sudo.");
            std::process::exit(1);
        }
    };

    eprintln!("\nDevice size: {:>14} bytes  ({:.2} GB)",
              fmt_commas(dev.size()), dev.size() as f64 / 1e9);

    // ── 1. Partition map ──────────────────────────────────────────
    eprintln!("\n[1] Parsing partition map …");
    let parts = partition::parse(&dev);
    for p in &parts {
        eprintln!("  Partition {}: {}  start={}  size={} sectors",
                  p.index, p.fs_type, p.lba_start, p.lba_size);
    }

    let mut all_files: Vec<RecoveredFile> = Vec::new();

    for part in &parts {
        eprintln!("\n[2] Filesystem scan — Partition {} ({})", part.index, part.fs_type);

        if !cli.carve_only {
            // FAT
            let fat = FatRecovery::new(&dev, part);
            let found = fat.recover();
            if !found.is_empty() {
                eprintln!("    FAT recovered: {} files", found.len());
                all_files.extend(found);
            }

            // exFAT
            let exfat = ExFatRecovery::new(&dev, part);
            let found = exfat.recover();
            if !found.is_empty() {
                eprintln!("    exFAT recovered: {} files", found.len());
                all_files.extend(found);
            }

            // HFS+
            let hfs = HfsPlusRecovery::new(&dev, part);
            let found = hfs.recover();
            if !found.is_empty() {
                eprintln!("    HFS+ recovered: {} files", found.len());
                all_files.extend(found);
            }
        }

        // ── Parallel SIMD carve ───────────────────────────────────
        if !cli.no_carve {
            eprintln!("\n[3] Deep file carving — Partition {} ({} GB)",
                      part.index, part.byte_size as f64 / 1e9);
            let prog   = Progress::new(part.byte_size);
            let carver = FileCarver::new(&dev, part);
            let found  = carver.recover(&prog);
            eprintln!("    Carve yielded {} fragments", found.len());
            all_files.extend(found);
        }
    }

    if is_dev { remount(&device_path); }

    // ── Dedup & write ─────────────────────────────────────────────
    eprintln!("\n[4] Deduplicating {} candidates …", all_files.len());
    let unique = deduplicate(all_files);
    eprintln!("    {} unique files after dedup", unique.len());

    eprintln!("\n[5] Writing files to {} …", output_dir.display());
    write_results(&unique, &output_dir);

    // ── Summary ───────────────────────────────────────────────────
    let mut by_source: HashMap<String, usize> = HashMap::new();
    let mut by_ext:    HashMap<String, usize> = HashMap::new();
    for f in &unique {
        *by_source.entry(f.source.to_string()).or_default() += 1;
        *by_ext.entry(f.ext.clone()).or_default() += 1;
    }

    let elapsed = run_start.elapsed().as_secs_f64();
    eprintln!("\n{}", "═".repeat(50));
    eprintln!("  RECOVERY COMPLETE");
    eprintln!("{}", "─".repeat(50));
    eprintln!("  Total unique files : {}", unique.len());
    eprintln!("  Total time         : {}", fmt_dur(elapsed as u64));
    eprintln!("\n  By source:");
    let mut src_vec: Vec<_> = by_source.iter().collect();
    src_vec.sort_by_key(|(k, _)| k.clone());
    for (src, cnt) in &src_vec { eprintln!("    {src:<10} {cnt}"); }
    eprintln!("\n  By type:");
    let mut ext_vec: Vec<_> = by_ext.iter().collect();
    ext_vec.sort_by_key(|(k, _)| k.clone());
    for (ext, cnt) in &ext_vec { eprintln!("    .{ext:<9} {cnt}"); }
    eprintln!("\n  Output: {}", output_dir.display());
    eprintln!("{}", "═".repeat(50));
}

// ── macOS helpers ─────────────────────────────────────────────────

fn diskutil(args: &[&str]) -> String {
    Command::new("diskutil")
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

fn unmount(path: &str) {
    let disk_id = std::path::Path::new(path)
        .file_name().unwrap().to_str().unwrap()
        .trim_start_matches('r');
    eprintln!("  Unmounting {disk_id} …");
    eprintln!("  {}", diskutil(&["unmountDisk", &format!("/dev/{disk_id}")]));
}

fn remount(path: &str) {
    let disk_id = std::path::Path::new(path)
        .file_name().unwrap().to_str().unwrap()
        .trim_start_matches('r');
    eprintln!("  Remounting {disk_id} …");
    eprintln!("  {}", diskutil(&["mountDisk", &format!("/dev/{disk_id}")]));
}

fn list_devices() {
    eprintln!("\nAvailable disks:\n{}", "─".repeat(50));
    let out = Command::new("diskutil").arg("list").output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    eprintln!("{out}");
    eprintln!("Use /dev/rdiskN (raw device) for best results.");
}

// ── Formatting helpers ────────────────────────────────────────────

fn fmt_dur(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 { format!("{h}h {m:02}m {s:02}s") }
    else if m > 0 { format!("{m}m {s:02}s") }
    else { format!("{s}s") }
}

fn fmt_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 { out.push(','); }
        out.push(c);
    }
    out.chars().rev().collect()
}

fn chrono_ts() -> String {
    // Simple timestamp without pulling in chrono crate
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Format as YYYYMMDD_HHMMSS approximation (good enough for a directory name)
    let s = secs % 86400;
    let d = secs / 86400;
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let sec = s % 60;
    // Days since epoch → approximate date (accurate for 2020-2030)
    let y = 1970 + d / 365;
    let doy = d % 365;
    let mo = doy / 30 + 1;
    let day = doy % 30 + 1;
    format!("{y:04}{mo:02}{day:02}_{h:02}{m:02}{sec:02}")
}
