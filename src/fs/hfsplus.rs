// fs/hfsplus.rs — HFS+ catalog B-Tree leaf node scanner

use crate::{device::RawDevice, types::*};
use std::path::Path;

pub struct HfsPlusRecovery<'a> {
    dev:  &'a RawDevice,
    base: u64,
}

impl<'a> HfsPlusRecovery<'a> {
    pub fn new(dev: &'a RawDevice, part: &PartitionInfo) -> Self {
        Self { dev, base: part.byte_start }
    }

    fn rd(&self, rel: u64, len: usize) -> Vec<u8> {
        self.dev.read_at(self.base + rel, len).unwrap_or_default()
    }

    fn parse_vh(&self) -> Option<(u32, u32, u32)> {
        // Volume Header sits at byte 1024 of the partition
        let raw = self.rd(1024, 512);
        if raw.len() < 512 { return None; }
        let sig = u16::from_be_bytes(raw[0..2].try_into().unwrap());
        if sig != 0x482B && sig != 0x4858 { return None; }  // H+ / HX

        let block_size    = u32::from_be_bytes(raw[40..44].try_into().unwrap());
        let block_size    = if block_size == 0 { 4096 } else { block_size };
        let cat_start_blk = u32::from_be_bytes(raw[344..348].try_into().unwrap());
        let cat_blk_count = u32::from_be_bytes(raw[348..352].try_into().unwrap());

        Some((block_size, cat_start_blk, cat_blk_count))
    }

    fn scan_node(&self, node: &[u8]) -> Vec<RecoveredFile> {
        let mut results = Vec::new();
        if node.len() < 14 { return results; }

        let node_type   = node[8];
        if node_type != 0xFF { return results; }   // 0xFF = leaf node

        let num_records = u16::from_be_bytes(node[10..12].try_into().unwrap()) as usize;
        let node_size   = node.len();

        for r in 0..num_records {
            let off_idx = node_size.saturating_sub((r + 1) * 2);
            if off_idx < 14 { break; }
            let rec_off = u16::from_be_bytes(node[off_idx..off_idx+2].try_into().unwrap()) as usize;
            if rec_off == 0 || rec_off + 6 > node_size { continue; }

            let rec     = &node[rec_off..];
            let key_len = u16::from_be_bytes(rec[0..2].try_into().unwrap()) as usize;
            if key_len < 6 { continue; }

            let data_off = 2 + key_len;
            if data_off + 2 > rec.len() { continue; }
            let rec_type = u16::from_be_bytes(rec[data_off..data_off+2].try_into().unwrap());

            // kHFSPlusFileRecord = 0x0100
            if rec_type != 0x0100 { continue; }
            if data_off + 248 > rec.len() { continue; }

            let data_size = u64::from_be_bytes(
                rec[data_off+88..data_off+96].try_into().unwrap()
            );
            let ext_start = u32::from_be_bytes(
                rec[data_off+96..data_off+100].try_into().unwrap()
            );

            if data_size == 0 || data_size > 4 * 1024u64.pow(3) { continue; }
            if ext_start == 0 { continue; }

            // Extract filename from catalog key
            let fname = if key_len >= 8 {
                let name_len = u16::from_be_bytes(rec[6..8].try_into().unwrap()) as usize;
                let name_end = 8 + name_len * 2;
                if name_end <= key_len + 2 && name_end <= rec.len() {
                    let wide: Vec<u16> = rec[8..name_end].chunks(2)
                        .map(|c| u16::from_be_bytes([c[0], c.get(1).copied().unwrap_or(0)]))
                        .collect();
                    String::from_utf16_lossy(&wide)
                } else {
                    "hfsplus_file".into()
                }
            } else {
                "hfsplus_file".into()
            };

            let ext = Path::new(&*fname)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let ext = normalise_ext(ext.as_str()).to_string();
            if !is_media_ext(&ext) { continue; }

            let read_len = (data_size as usize).min(200 * 1024 * 1024);
            let file_data = self.rd(ext_start as u64 * 4096, read_len);
            if file_data.is_empty() { continue; }

            let md5 = md5::compute(&file_data).0;
            results.push(RecoveredFile {
                name: fname.into(),
                ext,
                size: data_size as usize,
                data: file_data,
                source: Source::HfsPlus,
                confidence: Confidence::Medium,
                md5,
            });
        }
        results
    }

    pub fn recover(&self) -> Vec<RecoveredFile> {
        let (block_size, cat_start, cat_count) = match self.parse_vh() {
            Some(v) => v,
            None    => return vec![],
        };
        eprintln!("    Detected: HFS+  block={block_size}B");
        let mut results = Vec::new();
        for blk in cat_start..(cat_start + cat_count) {
            let node = self.rd(blk as u64 * block_size as u64, block_size as usize);
            results.extend(self.scan_node(&node));
        }
        eprintln!("    HFS+ found {} candidates", results.len());
        results
    }
}
