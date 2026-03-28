// fs/fat.rs — FAT12 / FAT16 / FAT32 filesystem scanner
//
// Walks the full directory tree (live + deleted entries).
// For deleted entries the FAT chain is typically zeroed, so we fall back
// to reading clusters sequentially from the stored start cluster.

use crate::{device::RawDevice, types::*};

pub struct FatRecovery<'a> {
    dev:  &'a RawDevice,
    base: u64,           // partition byte offset
}

#[derive(Clone)]
struct Bpb {
    fat_type:           FatType,
    bytes_per_sector:   u32,
    sectors_per_cluster:u32,
    cluster_size:       u32,
    fat_start_byte:     u64,
    data_start_byte:    u64,
    root_dir_start_byte:u64,
    root_dir_bytes:     u32,
    root_cluster:       u32,
}

#[derive(Clone, PartialEq)]
enum FatType { Fat12, Fat16, Fat32 }

impl<'a> FatRecovery<'a> {
    pub fn new(dev: &'a RawDevice, part: &crate::types::PartitionInfo) -> Self {
        Self { dev, base: part.byte_start }
    }

    fn rd(&self, rel: u64, len: usize) -> Vec<u8> {
        self.dev.read_at(self.base + rel, len).unwrap_or_default()
    }

    fn parse_bpb(&self) -> Option<Bpb> {
        let boot = self.rd(0, 512);
        if boot.len() < 512 { return None; }
        if boot[510] != 0x55 || boot[511] != 0xaa { return None; }

        let bps  = u16::from_le_bytes(boot[11..13].try_into().unwrap()) as u32;
        let bps  = if bps == 0 { 512 } else { bps };
        let spc  = boot[13] as u32;
        let spc  = if spc == 0 { 1 } else { spc };
        let rsvd = u16::from_le_bytes(boot[14..16].try_into().unwrap()) as u64;
        let nfat = boot[16] as u64;
        let rec  = u16::from_le_bytes(boot[17..19].try_into().unwrap()) as u32;
        let fat16= u16::from_le_bytes(boot[22..24].try_into().unwrap()) as u64;
        let tot16= u16::from_le_bytes(boot[19..21].try_into().unwrap()) as u64;
        let tot32= u32::from_le_bytes(boot[32..36].try_into().unwrap()) as u64;
        let fat32= u32::from_le_bytes(boot[36..40].try_into().unwrap()) as u64;
        let root_clus = u32::from_le_bytes(boot[44..48].try_into().unwrap());

        let fat_sz   = if fat32 > 0 { fat32 } else { fat16 };
        let root_secs= ((rec as u64 * 32) + bps as u64 - 1) / bps as u64;
        let data_start_sec = rsvd + nfat * fat_sz + root_secs;

        let total_sec = if tot32 > 0 { tot32 } else { tot16 };
        let data_sec  = total_sec.saturating_sub(data_start_sec);
        let cluster_count = data_sec / spc as u64;

        let fat_type = if cluster_count < 4085 {
            FatType::Fat12
        } else if cluster_count < 65525 {
            FatType::Fat16
        } else {
            FatType::Fat32
        };

        Some(Bpb {
            fat_type,
            bytes_per_sector:    bps,
            sectors_per_cluster: spc,
            cluster_size:        bps * spc,
            fat_start_byte:      rsvd * bps as u64,
            data_start_byte:     data_start_sec * bps as u64,
            root_dir_start_byte: (rsvd + nfat * fat_sz) * bps as u64,
            root_dir_bytes:      (root_secs * bps as u64) as u32,
            root_cluster:        root_clus,
        })
    }

    fn cluster_byte(&self, bpb: &Bpb, cluster: u32) -> u64 {
        bpb.data_start_byte + (cluster as u64 - 2) * bpb.cluster_size as u64
    }

    fn fat_entry(&self, bpb: &Bpb, cluster: u32) -> u32 {
        match bpb.fat_type {
            FatType::Fat32 => {
                let off = bpb.fat_start_byte + cluster as u64 * 4;
                let raw = self.rd(off, 4);
                if raw.len() < 4 { return 0x0FFF_FFFF; }
                u32::from_le_bytes(raw[..4].try_into().unwrap()) & 0x0FFF_FFFF
            }
            FatType::Fat16 => {
                let off = bpb.fat_start_byte + cluster as u64 * 2;
                let raw = self.rd(off, 2);
                if raw.len() < 2 { return 0xFFFF; }
                u16::from_le_bytes(raw[..2].try_into().unwrap()) as u32
            }
            FatType::Fat12 => {
                let off = bpb.fat_start_byte + cluster as u64 * 3 / 2;
                let raw = self.rd(off, 2);
                if raw.len() < 2 { return 0xFFF; }
                let val = u16::from_le_bytes(raw[..2].try_into().unwrap());
                if cluster & 1 == 1 { (val >> 4) as u32 } else { (val & 0x0FFF) as u32 }
            }
        }
    }

    fn is_eoc(&self, bpb: &Bpb, cluster: u32) -> bool {
        match bpb.fat_type {
            FatType::Fat32 => cluster >= 0x0FFF_FFF8,
            FatType::Fat16 => cluster >= 0xFFF8,
            FatType::Fat12 => cluster >= 0xFF8,
        }
    }

    fn read_cluster_chain(&self, bpb: &Bpb, start: u32, file_size: usize) -> Vec<u8> {
        let mut data    = Vec::with_capacity(file_size);
        let mut cluster = start;
        let cs          = bpb.cluster_size as usize;
        let max_iters   = file_size / cs + 8;

        for _ in 0..max_iters {
            if cluster < 2 { break; }
            let chunk = self.rd(self.cluster_byte(bpb, cluster), cs);
            data.extend_from_slice(&chunk);
            if data.len() >= file_size { break; }

            let nxt = self.fat_entry(bpb, cluster);
            if self.is_eoc(bpb, nxt) { break; }
            // Deleted file: FAT entry zeroed — continue sequentially
            cluster = if nxt >= 2 { nxt } else { cluster + 1 };
        }
        data.truncate(file_size);
        data
    }

    /// Read all clusters belonging to a directory, following the FAT chain.
    fn read_full_dir(&self, bpb: &Bpb, start_cluster: u32, is_root_1216: bool) -> Vec<u8> {
        if is_root_1216 {
            return self.rd(bpb.root_dir_start_byte, bpb.root_dir_bytes as usize);
        }
        let mut data    = Vec::new();
        let mut cluster = start_cluster;
        let mut visited = std::collections::HashSet::new();
        loop {
            if cluster < 2 || !visited.insert(cluster) { break; }
            data.extend_from_slice(
                &self.rd(self.cluster_byte(bpb, cluster), bpb.cluster_size as usize)
            );
            let nxt = self.fat_entry(bpb, cluster);
            if self.is_eoc(bpb, nxt) || nxt < 2 { break; }
            cluster = nxt;
        }
        data
    }

    fn scan_dir(
        &self,
        bpb:         &Bpb,
        start:       u32,
        is_root_1216: bool,
        depth:       u32,
        visited:     &mut std::collections::HashSet<u32>,
        results:     &mut Vec<RecoveredFile>,
    ) {
        if depth > 16 { return; }
        let key = if is_root_1216 { u32::MAX } else { start };
        if !visited.insert(key) { return; }

        let data = self.read_full_dir(bpb, start, is_root_1216);
        let mut lfn_parts: std::collections::BTreeMap<u8, String> = Default::default();
        let mut i = 0usize;

        while i + 32 <= data.len() {
            let entry  = &data[i..i+32];
            let first  = entry[0];
            let attrs  = entry[11];
            i += 32;

            if first == 0x00 { break; }

            // LFN entry
            if attrs == 0x0F {
                let seq   = entry[0] & 0x1F;
                let chars: Vec<u8> = entry[1..11].iter().step_by(2)
                    .chain(entry[14..26].iter().step_by(2))
                    .chain(entry[28..32].iter().step_by(2))
                    .copied().collect();
                // Rebuild u16 pairs
                let wide: Vec<u16> = chars.chunks(2)
                    .map(|c| u16::from_le_bytes([c[0], c.get(1).copied().unwrap_or(0)]))
                    .collect();
                let s = String::from_utf16_lossy(&wide)
                    .trim_end_matches(['\0', '\u{FFFF}'])
                    .to_string();
                lfn_parts.insert(seq, s);
                continue;
            }

            let long_name = if !lfn_parts.is_empty() {
                let s = lfn_parts.values().cloned().collect::<String>();
                lfn_parts.clear();
                s
            } else {
                String::new()
            };

            let is_dir     = attrs & 0x10 != 0;
            let is_deleted = first == 0xE5;
            let is_volume  = attrs & 0x08 != 0;
            if is_volume { continue; }

            // Decode 8.3 name
            let name_bytes: Vec<u8> = if is_deleted {
                std::iter::once(b'_').chain(entry[1..8].iter().copied()).collect()
            } else {
                entry[0..8].to_vec()
            };
            let short_name = String::from_utf8_lossy(
                name_bytes.trim_ascii_end()
            ).to_string();
            let raw_ext = entry[8..11].trim_ascii_end().to_vec();
            let ext_str  = String::from_utf8_lossy(&raw_ext).to_ascii_lowercase();
            let ext_str  = normalise_ext(ext_str.trim());

            let display_name = if !long_name.is_empty() { &long_name } else { &short_name };

            let hi      = u16::from_le_bytes(entry[20..22].try_into().unwrap()) as u32;
            let lo      = u16::from_le_bytes(entry[26..28].try_into().unwrap()) as u32;
            let cluster = (hi << 16) | lo;
            let file_sz = u32::from_le_bytes(entry[28..32].try_into().unwrap()) as usize;

            if is_deleted && !is_dir {
                if file_sz > 0 && is_media_ext(ext_str) && cluster >= 2 {
                    let file_data = self.read_cluster_chain(bpb, cluster, file_sz);
                    if !file_data.is_empty() {
                        let conf = if file_data.len() >= file_sz {
                            Confidence::High
                        } else {
                            Confidence::Medium
                        };
                        results.push(make_file(
                            display_name, ext_str,
                            file_sz, file_data,
                            fat_source(&bpb.fat_type), conf,
                        ));
                    }
                }
            } else if !is_deleted && !is_dir && cluster >= 2 && file_sz > 0 {
                if is_media_ext(ext_str) {
                    let file_data = self.read_cluster_chain(bpb, cluster, file_sz);
                    if !file_data.is_empty() {
                        results.push(make_file(
                            display_name, ext_str,
                            file_sz, file_data,
                            fat_source(&bpb.fat_type), Confidence::High,
                        ));
                    }
                }
            } else if !is_deleted && is_dir && cluster >= 2 {
                let sname = short_name.trim().to_string();
                if sname != "." && sname != ".." {
                    self.scan_dir(bpb, cluster, false, depth + 1, visited, results);
                }
            }
        }
    }

    pub fn recover(&self) -> Vec<RecoveredFile> {
        let bpb = match self.parse_bpb() {
            Some(b) => b,
            None    => return vec![],
        };
        eprintln!("    Detected: {:?}  cluster={}B",
                  bpb.fat_type, bpb.cluster_size);
        let mut results = Vec::new();
        let mut visited = std::collections::HashSet::new();
        match bpb.fat_type {
            FatType::Fat12 | FatType::Fat16 =>
                self.scan_dir(&bpb, 0, true,  0, &mut visited, &mut results),
            FatType::Fat32 =>
                self.scan_dir(&bpb, bpb.root_cluster, false, 0, &mut visited, &mut results),
        }
        results
    }
}

fn fat_source(ft: &FatType) -> Source {
    match ft {
        FatType::Fat12 => Source::Fat12,
        FatType::Fat16 => Source::Fat16,
        FatType::Fat32 => Source::Fat32,
    }
}

fn make_file(name: &str, ext: &str, size: usize, data: Vec<u8>,
             source: Source, confidence: Confidence) -> RecoveredFile {
    let md5 = md5::compute(&data).0;
    RecoveredFile {
        name: name.to_string(),
        ext:  normalise_ext(ext).to_string(),
        size, data, source, confidence, md5,
    }
}

impl std::fmt::Debug for FatType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FatType::Fat12 => write!(f, "FAT12"),
            FatType::Fat16 => write!(f, "FAT16"),
            FatType::Fat32 => write!(f, "FAT32"),
        }
    }
}

trait TrimAsciiEnd {
    fn trim_ascii_end(&self) -> &Self;
}
impl TrimAsciiEnd for [u8] {
    fn trim_ascii_end(&self) -> &Self {
        let mut end = self.len();
        while end > 0 && (self[end-1] == b' ' || self[end-1] == 0) { end -= 1; }
        &self[..end]
    }
}
