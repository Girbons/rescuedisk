// partition.rs — MBR and GPT partition map parsing

use crate::{device::RawDevice, types::PartitionInfo};

pub fn parse(dev: &RawDevice) -> Vec<PartitionInfo> {
    let sector0 = match dev.read_at(0, 512) {
        Ok(b) if b.len() >= 512 => b,
        _ => return vec![],
    };

    // GPT protective MBR: partition type 0xEE at entry 0 (offset 450)
    if sector0[450] == 0xEE {
        if let Some(parts) = parse_gpt(dev) {
            if !parts.is_empty() {
                return parts;
            }
        }
    }

    let parts = parse_mbr(&sector0, dev.size());
    if parts.is_empty() {
        // Treat whole device as a single raw partition
        vec![PartitionInfo {
            index:      0,
            fs_type:    "RAW".into(),
            lba_start:  0,
            lba_size:   dev.size() / 512,
            byte_start: 0,
            byte_size:  dev.size(),
        }]
    } else {
        parts
    }
}

fn mbr_fs_name(type_byte: u8) -> String {
    match type_byte {
        0x01 => "FAT12",
        0x04 | 0x06 | 0x0E => "FAT16",
        0x0B | 0x0C => "FAT32",
        0x07 => "exFAT/NTFS",
        0x0F => "Extended",
        0xAF => "HFS+",
        0xEE => "GPT",
        0xEF => "EFI",
        b    => return format!("Unknown(0x{b:02X})"),
    }
    .to_string()
}

fn parse_mbr(sector0: &[u8], _dev_size: u64) -> Vec<PartitionInfo> {
    let mut parts = Vec::new();
    for i in 0..4usize {
        let base      = 446 + i * 16;
        let type_byte = sector0[base + 4];
        let lba_start = u32::from_le_bytes(sector0[base+8..base+12].try_into().unwrap()) as u64;
        let lba_size  = u32::from_le_bytes(sector0[base+12..base+16].try_into().unwrap()) as u64;
        if lba_size == 0 { continue; }
        parts.push(PartitionInfo {
            index:      i,
            fs_type:    mbr_fs_name(type_byte),
            lba_start,
            lba_size,
            byte_start: lba_start * 512,
            byte_size:  lba_size  * 512,
        });
    }
    parts
}

fn parse_gpt(dev: &RawDevice) -> Option<Vec<PartitionInfo>> {
    let header = dev.read_at(512, 512).ok()?;
    if &header[..8] != b"EFI PART" { return None; }

    let part_entry_lba   = u64::from_le_bytes(header[72..80].try_into().unwrap());
    let num_entries      = u32::from_le_bytes(header[80..84].try_into().unwrap()) as usize;
    let entry_size       = u32::from_le_bytes(header[84..88].try_into().unwrap()) as usize;

    let mut parts = Vec::new();
    for i in 0..num_entries.min(128) {
        let offset = part_entry_lba * 512 + (i * entry_size) as u64;
        let entry  = dev.read_at(offset, entry_size).ok()?;
        if entry.len() < 128 { break; }

        let type_guid = parse_guid(&entry[0..16]);
        if type_guid == "00000000-0000-0000-0000-000000000000" { continue; }

        let lba_start = u64::from_le_bytes(entry[32..40].try_into().unwrap());
        let lba_end   = u64::from_le_bytes(entry[40..48].try_into().unwrap());
        let lba_size  = lba_end.saturating_sub(lba_start) + 1;

        let fs_type = match type_guid.as_str() {
            "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7" => "FAT/exFAT/data".into(),
            "48465300-0000-11AA-AA11-00306543ECAC"  => "HFS+".into(),
            "7C3457EF-0000-11AA-AA11-00306543ECAC"  => "APFS".into(),
            "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"  => "EFI".into(),
            g => format!("Unknown({})", &g[..8]),
        };

        parts.push(PartitionInfo {
            index:      i,
            fs_type,
            lba_start,
            lba_size,
            byte_start: lba_start * 512,
            byte_size:  lba_size  * 512,
        });
    }
    Some(parts)
}

fn parse_guid(raw: &[u8]) -> String {
    let a = u32::from_le_bytes(raw[0..4].try_into().unwrap());
    let b = u16::from_le_bytes(raw[4..6].try_into().unwrap());
    let c = u16::from_le_bytes(raw[6..8].try_into().unwrap());
    let d = hex::encode_upper(&raw[8..10]);
    let e = hex::encode_upper(&raw[10..16]);
    format!("{a:08X}-{b:04X}-{c:04X}-{d}-{e}")
}

/// Tiny hex helper (avoids pulling in the `hex` crate just for this).
mod hex {
    pub fn encode_upper(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02X}")).collect()
    }
}
