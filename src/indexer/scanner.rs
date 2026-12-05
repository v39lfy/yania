use std::collections::HashSet;

use tracing::warn;

use crate::error::Result;
use crate::fs::FileSystem;
use crate::store::repo::IndexManifest;

/// Result of comparing live [`FileSystem`] contents against the in-memory [`IndexManifest`].
#[derive(Debug, Default, Clone)]
pub struct ReconcilePlan {
    pub to_upsert: Vec<String>,
    pub to_delete: Vec<String>,
    pub metadata_only_updates: Vec<(String, i64, i64)>,
    pub skipped_fast_path: usize,
    pub skipped_same_hash: usize,
}

/// Perform a 3-way reconciliation between live [`FileSystem`] entries and the LanceDB manifest:
/// 1. Fast-Path skip when `(mtime_ns, file_size)` match.
/// 2. Content verification via `blake3` when metadata changed (`touch`, `git checkout`).
/// 3. Queue new/modified paths for upsert and missing manifest paths for deletion.
pub async fn compute_reconcile_plan(
    fs: &dyn FileSystem,
    manifest: &IndexManifest,
) -> Result<ReconcilePlan> {
    let entries = fs.list_markdown_files().await?;
    let mut plan = ReconcilePlan::default();
    let mut seen = HashSet::with_capacity(entries.len());

    for entry in entries {
        seen.insert(entry.rel_path.clone());

        if let Some(existing) = manifest.get(&entry.rel_path) {
            if entry.meta.mtime_ns != 0
                && existing.mtime_ns == entry.meta.mtime_ns
                && existing.file_size == entry.meta.file_size
            {
                plan.skipped_fast_path += 1;
                continue;
            }

            match fs.read_bytes(&entry.rel_path).await {
                Ok(bytes) => {
                    let hash = blake3::hash(&bytes).to_hex().to_string();
                    if hash == existing.file_hash {
                        plan.skipped_same_hash += 1;
                        plan.metadata_only_updates.push((
                            entry.rel_path,
                            entry.meta.mtime_ns,
                            entry.meta.file_size,
                        ));
                    } else {
                        plan.to_upsert.push(entry.rel_path);
                    }
                }
                Err(err) => {
                    warn!(rel_path = %entry.rel_path, error = %err, "failed to read file during reconcile; will retry in upsert");
                    plan.to_upsert.push(entry.rel_path);
                }
            }
        } else {
            plan.to_upsert.push(entry.rel_path);
        }
    }

    for rel_path in manifest.keys() {
        if !seen.contains(rel_path) {
            plan.to_delete.push(rel_path.clone());
        }
    }

    plan.to_upsert.sort();
    plan.to_delete.sort();
    Ok(plan)
}
