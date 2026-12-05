use lancedb::DistanceType;
use lancedb::index::Index;
use lancedb::index::vector::{IvfHnswSqIndexBuilder, IvfPqIndexBuilder};
use lancedb::table::OptimizeAction;
use tracing::{info, warn};

use crate::config::VectorIndexKind;
use crate::error::Result;
use crate::store::LanceStore;

impl LanceStore {
    /// Run LanceDB compaction & version pruning (`OptimizeAction::All`) to merge small fragments
    /// and clean up tombstones created by incremental delete + add cycles.
    ///
    /// `OptimizeAction::All` also refreshes any existing indices, so an ANN index built earlier
    /// picks up rows added since it was trained.
    pub async fn optimize_all(&self) -> Result<()> {
        let stats = self.table.optimize(OptimizeAction::All).await?;
        info!(?stats, "completed LanceDB table optimization");

        // Keep FTS index fresh if one already exists on this table.
        if let Ok(indices) = self.table.list_indices().await {
            if indices
                .iter()
                .any(|idx| idx.columns.iter().any(|c| c == "content"))
            {
                if let Err(err) = self.ensure_fts_index().await {
                    warn!(error = %err, "failed to refresh FTS index after optimize");
                }
            }
        }
        Ok(())
    }

    /// Whether an ANN index currently exists on the `vector` column.
    pub async fn has_vector_index(&self) -> Result<bool> {
        let indices = self.table.list_indices().await?;
        Ok(indices
            .iter()
            .any(|idx| idx.columns.iter().any(|c| c == "vector")))
    }

    /// Build an ANN vector index once the table grows past `min_rows`.
    ///
    /// Below that threshold a brute-force scan is both faster and exact (100% recall), so no
    /// index is built — matching the "lightweight scale-adaptive index" design in architecture.md §4.2.
    ///
    /// Must be called only from the Single-Writer actor: index creation is a committing operation
    /// and concurrent writers would hit a version conflict.
    ///
    /// Returns `true` when an index was actually created by this call.
    pub async fn ensure_vector_index(
        &self,
        min_rows: usize,
        kind: VectorIndexKind,
    ) -> Result<bool> {
        if kind == VectorIndexKind::None {
            return Ok(false);
        }
        let threshold = min_rows.max(1);
        let rows = self.count_rows().await?;
        if rows < threshold {
            return Ok(false);
        }
        if self.has_vector_index().await? {
            return Ok(false);
        }

        // Partition count scales with corpus size; ~sqrt(n) keeps partitions reasonably sized
        // without over-fragmenting a small corpus.
        let num_partitions = ((rows as f64).sqrt().round() as u32).clamp(1, 4096);
        // IVF training samples `sample_rate * num_partitions` vectors. Lance's default (256) would
        // ask for far more vectors than a freshly-crossed 10k-row corpus has, so derive it from
        // the actual row count instead.
        let sample_rate = ((rows / num_partitions as usize) as u32).clamp(2, 256);
        // PQ trains one k-means per sub-vector with `2^num_bits` centroids, so it cannot fit more
        // centroids than it has training rows; IVF samples `sample_rate * num_partitions` of them.
        let train_rows = rows.min(num_partitions as usize * sample_rate as usize);
        let index = match kind {
            VectorIndexKind::IvfPq => {
                let Some(num_bits) = pq_num_bits(train_rows) else {
                    // Too few vectors to train any codebook. A corpus this small is scanned
                    // exactly in microseconds anyway, so skipping is correct *and* cheaper.
                    warn!(
                        rows,
                        train_rows,
                        "corpus too small to train a PQ codebook; keeping brute-force exact scan"
                    );
                    return Ok(false);
                };
                Index::IvfPq(
                    IvfPqIndexBuilder::default()
                        .distance_type(DistanceType::Cosine)
                        .num_partitions(num_partitions)
                        .sample_rate(sample_rate)
                        .num_bits(num_bits),
                )
            }
            VectorIndexKind::HnswSq => Index::IvfHnswSq(
                IvfHnswSqIndexBuilder::default()
                    .distance_type(DistanceType::Cosine)
                    .num_partitions(num_partitions)
                    .sample_rate(sample_rate),
            ),
            VectorIndexKind::None => unreachable!("handled above"),
        };

        info!(
            rows,
            num_partitions,
            sample_rate,
            ?kind,
            "building ANN vector index on `vector` (crossed the min-rows threshold)"
        );
        self.table
            .create_index(&["vector"], index)
            .replace(true)
            .execute()
            .await?;
        self.mark_vector_index_active(true);
        info!("ANN vector index built");
        Ok(true)
    }
}

/// PQ codebook width for a training set of `train_rows` vectors, or `None` when it is too small
/// to train any codebook.
///
/// `lance_index`'s `ProductQuantizer::transform` only implements **4 and 8 bits** — anything else
/// fails at *query* time with `num_bits N not supported`, not at build time, so the value must be
/// chosen here. 8 bits needs 256 centroids; below that fall back to 4 bits (16 centroids).
fn pq_num_bits(train_rows: usize) -> Option<u32> {
    match train_rows {
        n if n >= 256 => Some(8),
        n if n >= 16 => Some(4),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::pq_num_bits;

    #[test]
    fn pq_bits_only_use_lance_supported_widths() {
        assert_eq!(pq_num_bits(0), None);
        assert_eq!(pq_num_bits(15), None, "fewer rows than 4-bit centroids");
        assert_eq!(pq_num_bits(16), Some(4));
        assert_eq!(pq_num_bits(42), Some(4));
        assert_eq!(pq_num_bits(255), Some(4));
        assert_eq!(pq_num_bits(256), Some(8));
        assert_eq!(pq_num_bits(100_000), Some(8), "capped at Lance's default");
    }
}
