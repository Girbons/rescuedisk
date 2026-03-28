// writer.rs — MD5 deduplication and organised file output

use crate::types::RecoveredFile;
use std::collections::HashMap;
use std::path::Path;

/// Remove duplicates by MD5 hash, keeping the highest-confidence copy.
pub fn deduplicate(mut files: Vec<RecoveredFile>) -> Vec<RecoveredFile> {
    // Sort so High confidence comes before Medium before Low
    files.sort_by_key(|f| match f.confidence {
        crate::types::Confidence::High   => 0u8,
        crate::types::Confidence::Medium => 1,
        crate::types::Confidence::Low    => 2,
    });

    let mut seen: HashMap<[u8; 16], ()> = HashMap::new();
    files.retain(|f| seen.insert(f.md5, ()).is_none());
    files
}

/// Write all recovered files to output_dir / source / ext / name.
pub fn write_results(files: &[RecoveredFile], output_dir: &Path) {
    let mut counters: HashMap<String, u32> = HashMap::new();

    for f in files {
        let subdir = output_dir.join(f.source.to_string()).join(&f.ext);
        if let Err(e) = std::fs::create_dir_all(&subdir) {
            eprintln!("  mkdir error {}: {e}", subdir.display());
            continue;
        }

        let idx = counters.entry(f.ext.clone()).or_default();
        let stem = Path::new(&f.name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("file");
        let safe: String = stem.chars()
            .filter(|c| c.is_alphanumeric() || "._- ".contains(*c))
            .take(64)
            .collect();
        let dest = subdir.join(format!("{safe}_{idx:04}.{}", f.ext));
        *idx += 1;

        if let Err(e) = std::fs::write(&dest, &f.data) {
            eprintln!("  write error {}: {e}", dest.display());
        }
    }
}
