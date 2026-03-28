// types.rs — shared data structures used across all modules

/// A successfully recovered (or carved) file.
#[derive(Debug, Clone)]
pub struct RecoveredFile {
    pub name:       String,
    pub ext:        String,
    pub size:       usize,
    pub data:       Vec<u8>,
    pub source:     Source,
    pub confidence: Confidence,
    pub md5:        [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Source {
    Fat12,
    Fat16,
    Fat32,
    ExFat,
    HfsPlus,
    Carve,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Fat12   => write!(f, "FAT12"),
            Source::Fat16   => write!(f, "FAT16"),
            Source::Fat32   => write!(f, "FAT32"),
            Source::ExFat   => write!(f, "exFAT"),
            Source::HfsPlus => write!(f, "HFS+"),
            Source::Carve   => write!(f, "Carve"),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Confidence {
    High,
    Medium,
    Low,
}

impl std::fmt::Display for Confidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Confidence::High   => write!(f, "High"),
            Confidence::Medium => write!(f, "Medium"),
            Confidence::Low    => write!(f, "Low"),
        }
    }
}

/// Parsed partition entry from MBR or GPT.
#[derive(Debug, Clone)]
pub struct PartitionInfo {
    pub index:      usize,
    pub fs_type:    String,
    pub lba_start:  u64,
    pub lba_size:   u64,
    pub byte_start: u64,
    pub byte_size:  u64,
}

/// Media file extensions we want to recover.
pub const MEDIA_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "bmp", "heic", "heif",
    "mp4", "mov", "avi", "mkv", "3gp", "m4v",
    "cr2", "cr3", "nef", "arw", "orf", "rw2", "dng", "raf",
];

pub fn is_media_ext(ext: &str) -> bool {
    let e = if ext == "jpeg" { "jpg" } else { ext };
    MEDIA_EXTENSIONS.contains(&e)
}

pub fn normalise_ext(ext: &str) -> &str {
    if ext == "jpeg" { "jpg" } else { ext }
}
