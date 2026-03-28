// fs/exfat.rs — exFAT filesystem scanner
//
// Handles both live (0x85) and deleted (0x05) File directory entries.
// Name fragments are stripped of NUL and U+FFFF padding before assembly.

use crate::{device::RawDevice, types::*};
use std::collections::HashSet;
use std::path::Path;

pub struct ExFatRecovery<'a> {
    dev:  &'a RawDevice,
    base: u64,
}

struct Boot {
    sector_size:     u64,
    cluster_size:    u64,
    fat_start_byte:  u64,
    data_start_byte: u64,
    root_cluster:    u32,
}

impl<'a> ExFatRecovery<'a> {
    pub fn new(dev: &'a RawDevice, part: &PartitionInfo) -> Self {
        Self { dev, base: part.byte_start }
    }

    fn rd(&self, rel: u64, len: usize) -> Vec<u8> {
        self.dev.read_at(self.base + rel, len).unwrap_or_default()
    }

    fn parse_boot(&self) -> Option<Boot> {
        let boot = self.rd(0, 512);
        if boot.get(3..11) != Some(b"EXFAT   ") { return None; }

        let sector_pow2  = boot[108] as u64;
        let cluster_pow2 = boot[109] as u64;
        let sector_size  = 1u64 << sector_pow2;
        let cluster_size = (1u64 << cluster_pow2) * sector_size;
        let fat_offset   = u32::from_le_bytes(boot[80..84].try_into().unwrap()) as u64;
        let heap_offset  = u32::from_le_bytes(boot[88..92].try_into().unwrap()) as u64;
        let root_cluster = u32::from_le_bytes(boot[96..100].try_into().unwrap());

        Some(Boot {
            sector_size,
            cluster_size,
            fat_start_byte:  fat_offset  * sector_size,
            data_start_byte: heap_offset * sector_size,
            root_cluster,
        })
    }

    fn cluster_byte(&self, boot: &Boot, cluster: u32) -> u64 {
        boot.data_start_byte + (cluster as u64 - 2) * boot.cluster_size
    }

    fn fat_entry(&self, boot: &Boot, cluster: u32) -> u32 {
        let off = boot.fat_start_byte + cluster as u64 * 4;
        let raw = self.rd(off, 4);
        if raw.len() < 4 { return 0xFFFF_FFFF; }
        u32::from_le_bytes(raw[..4].try_into().unwrap())
    }

    fn read_chain(&self, boot: &Boot, start: u32, size: usize) -> Vec<u8> {
        let mut data    = Vec::with_capacity(size);
        let mut cluster = start;
        let cs          = boot.cluster_size as usize;
        let max_iters   = size / cs + 8;

        for _ in 0..max_iters {
            if cluster < 2 || cluster >= 0xFFFF_FFF8 { break; }
            data.extend_from_slice(&self.rd(self.cluster_byte(boot, cluster), cs));
            if data.len() >= size { break; }
            let nxt = self.fat_entry(boot, cluster);
            cluster = if nxt >= 2 { nxt } else { cluster + 1 };
        }
        data.truncate(size);
        data
    }

    fn read_full_dir(&self, boot: &Boot, start: u32) -> Vec<u8> {
        let mut data    = Vec::new();
        let mut cluster = start;
        let mut seen    = HashSet::new();
        loop {
            if cluster < 2 || !seen.insert(cluster) { break; }
            data.extend_from_slice(
                &self.rd(self.cluster_byte(boot, cluster), boot.cluster_size as usize)
            );
            let nxt = self.fat_entry(boot, cluster);
            if nxt < 2 || nxt >= 0xFFFF_FFF8 { break; }
            cluster = nxt;
        }
        data
    }

    fn scan_dir(&self, boot: &Boot, cluster: u32, depth: u32,
                visited: &mut HashSet<u32>, results: &mut Vec<RecoveredFile>) {
        if depth > 16 || !visited.insert(cluster) { return; }

        let data = self.read_full_dir(boot, cluster);
        let mut i = 0usize;

        while i + 32 <= data.len() {
            let entry     = &data[i..i+32];
            let etype     = entry[0];
            let in_use    = etype & 0x80 != 0;
            let base_type = etype & 0x7F;

            // Skip bitmap / label / upcase entries
            if base_type <= 0x03 { i += 32; continue; }

            // File entry: 0x85 (live) or 0x05 (deleted)
            if base_type == 0x05 {
                let is_deleted = !in_use;
                let sec_count  = entry[1] as usize;
                let mut name   = String::new();
                let mut size   = 0u64;
                let mut start  = 0u32;

                for s in 0..sec_count {
                    let si = i + 32 + s * 32;
                    if si + 32 > data.len() { break; }
                    let se      = &data[si..si+32];
                    let se_type = se[0] & 0x7F;

                    if se_type == 0x40 {
                        // Stream Extension
                        size  = u64::from_le_bytes(se[8..16].try_into().unwrap());
                        start = u32::from_le_bytes(se[20..24].try_into().unwrap());
                    } else if se_type == 0x41 {
                        // File Name — strip NUL and U+FFFF padding
                        let wide: Vec<u16> = se[2..32].chunks(2)
                            .map(|c| u16::from_le_bytes([c[0], c.get(1).copied().unwrap_or(0)]))
                            .collect();
                        let frag = String::from_utf16_lossy(&wide);
                        name.push_str(frag.trim_end_matches(['\0', '\u{FFFF}']));
                    }
                }

                if !name.is_empty() && size > 0 && start >= 2 {
                    let ext = Path::new(&name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let ext = normalise_ext(ext.as_str()).to_string();

                    if is_media_ext(&ext) {
                        let file_data = self.read_chain(boot, start, size as usize);
                        if !file_data.is_empty() {
                            let conf = if !is_deleted || file_data.len() >= size as usize {
                                Confidence::High
                            } else {
                                Confidence::Medium
                            };
                            let md5 = md5::compute(&file_data).0;
                            results.push(RecoveredFile {
                                name: name.clone(),
                                ext,
                                size: size as usize,
                                data: file_data,
                                source: Source::ExFat,
                                confidence: conf,
                                md5,
                            });
                        }
                    }
                }

                i += (1 + sec_count) * 32;
                continue;
            }

            i += 32;
        }
    }

    pub fn recover(&self) -> Vec<RecoveredFile> {
        let boot = match self.parse_boot() {
            Some(b) => b,
            None    => return vec![],
        };
        eprintln!("    Detected: exFAT  cluster={}B", boot.cluster_size);
        let mut results = Vec::new();
        let mut visited = HashSet::new();
        self.scan_dir(&boot, boot.root_cluster, 0, &mut visited, &mut results);
        results
    }
}
