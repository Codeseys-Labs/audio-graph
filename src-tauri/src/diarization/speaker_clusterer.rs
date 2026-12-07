//! Anonymous speaker clustering over model embeddings. No inference or I/O.

use kodama::{Method, linkage};
use nalgebra::{DMatrix, linalg::SymmetricEigen};
use std::{cmp::Reverse, collections::BinaryHeap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClusteringAlgorithm {
    #[default]
    AverageLinkage,
    NmeSpectral,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClustererConfig {
    pub algorithm: ClusteringAlgorithm,
    /// Cosine distance cut for AHC and the spectral single-speaker/short-input guard.
    pub distance_threshold: f32,
    pub min_clusters: Option<usize>,
    /// AHC is unbounded by default; NME searches up to 12 by default.
    pub max_clusters: Option<usize>,
}

impl Default for ClustererConfig {
    fn default() -> Self {
        Self {
            algorithm: ClusteringAlgorithm::AverageLinkage,
            distance_threshold: super::clustering::DEFAULT_CLUSTERING_THRESHOLD,
            min_clusters: None,
            max_clusters: None,
        }
    }
}

/// One label per input, numbered by first appearance. Invalid embeddings
/// (empty, non-finite, zero norm or inconsistent dimension) abstain with None.
/// Bounds count only valid embeddings; the upper bound wins if they conflict.
pub fn cluster_embeddings(embeddings: &[Vec<f32>], config: ClustererConfig) -> Vec<Option<usize>> {
    cluster_embeddings_with_constraints(embeddings, config, &[])
}

/// Hard cannot-link edges refer to indices in the original embeddings.
/// Simultaneous speakers must remain distinct even when this exceeds max_clusters.
pub(crate) fn cluster_embeddings_with_constraints(
    embeddings: &[Vec<f32>],
    config: ClustererConfig,
    cannot_link: &[(usize, usize)],
) -> Vec<Option<usize>> {
    let mut labels = vec![None; embeddings.len()];
    let mut valid = Vec::new();
    let mut indices = Vec::new();
    let mut dimension = None;
    for (index, embedding) in embeddings.iter().enumerate() {
        if embedding.is_empty() || embedding.iter().any(|x| !x.is_finite()) {
            continue;
        }
        let norm = embedding
            .iter()
            .map(|&x| f64::from(x).powi(2))
            .sum::<f64>()
            .sqrt();
        if norm == 0.0 || dimension.is_some_and(|d| d != embedding.len()) {
            continue;
        }
        dimension = Some(embedding.len());
        valid.push(
            embedding
                .iter()
                .map(|&x| f64::from(x) / norm)
                .collect::<Vec<_>>(),
        );
        indices.push(index);
    }
    let n = valid.len();
    if n == 0 {
        return labels;
    }
    let max = config
        .max_clusters
        .unwrap_or(match config.algorithm {
            ClusteringAlgorithm::AverageLinkage => n,
            ClusteringAlgorithm::NmeSpectral => 12,
        })
        .clamp(1, n);
    let min = config.min_clusters.unwrap_or(1).clamp(1, max);
    let mut valid_index = vec![None; embeddings.len()];
    for (i, &original) in indices.iter().enumerate() {
        valid_index[original] = Some(i);
    }
    let conflicts: Vec<_> = cannot_link
        .iter()
        .filter_map(|&(a, b)| Some((valid_index[a]?, valid_index[b]?)))
        .collect();
    let threshold = if config.distance_threshold.is_finite() {
        f64::from(config.distance_threshold.clamp(0.0, 2.0))
    } else {
        f64::from(ClustererConfig::default().distance_threshold)
    };
    let partition = if max == 1 {
        vec![0; n]
    } else if config.algorithm == ClusteringAlgorithm::NmeSpectral && n >= 4 {
        // Sparse p-NN graphs can fracture even a coherent single speaker.
        // Only accept a one-speaker AHC decision at a conservative cut;
        // otherwise use NME's independent model-order selection.
        let coherent = min == 1 && {
            let coarse = ahc(&valid, threshold.min(0.5), 1, n);
            coarse.iter().all(|&label| label == coarse[0])
        };
        if coherent {
            vec![0; n]
        } else if valid[1..]
            .iter()
            .all(|row| cosine(&valid[0], row) >= 1.0 - 1e-12)
        {
            ahc(&valid, threshold, min, max)
        } else {
            spectral(&valid, min, max)
        }
    } else {
        ahc_with_constraints(&valid, threshold, min, max, &conflicts, None)
    };
    // Spectral model-order estimation and k-means (including the single-speaker
    // guards) propose groups. Split conflicting groups by constrained average
    // linkage in cosine space, keeping unrelated spectral groups intact.
    let partition = if conflicts.iter().any(|&(a, b)| partition[a] == partition[b]) {
        ahc_with_constraints(&valid, 2.0, 1, 1, &conflicts, Some(&partition))
    } else {
        partition
    };
    let mut canonical = vec![None; n];
    let mut next = 0;
    for (index, group) in indices.into_iter().zip(partition) {
        labels[index] = Some(*canonical[group].get_or_insert_with(|| {
            let id = next;
            next += 1;
            id
        }));
    }
    labels
}

fn cosine(a: &[f64], b: &[f64]) -> f64 {
    if a == b {
        return 1.0;
    }
    a.iter()
        .zip(b)
        .map(|(a, b)| a * b)
        .sum::<f64>()
        .clamp(-1.0, 1.0)
}

fn ahc(x: &[Vec<f64>], threshold: f64, min: usize, max: usize) -> Vec<usize> {
    let n = x.len();
    let mut distances = Vec::with_capacity(n * (n - 1) / 2);
    for (i, a) in x.iter().enumerate() {
        distances.extend(x[i + 1..].iter().map(|b| 1.0 - cosine(a, b)));
    }
    // Input-order condensed distances and kodama's deterministic linkage traversal
    // resolve equal dissimilarities consistently without perturbing the distances.
    let tree = linkage(&mut distances, n, Method::Average);
    let mut parent: Vec<_> = (0..n).collect();
    let mut representative: Vec<_> = (0..n).collect();
    let mut count = n;
    for step in tree.steps() {
        if count <= min || (count <= max && step.dissimilarity > threshold) {
            break;
        }
        let a = representative[step.cluster1];
        let b = representative[step.cluster2];
        parent[b] = a;
        representative.push(a);
        count -= 1;
    }
    for i in 0..n {
        let mut root = parent[i];
        while parent[root] != root {
            root = parent[root];
        }
        parent[i] = root;
    }
    parent
}

fn ahc_with_constraints(
    x: &[Vec<f64>],
    threshold: f64,
    min: usize,
    max: usize,
    conflicts: &[(usize, usize)],
    partition: Option<&[usize]>,
) -> Vec<usize> {
    if conflicts.is_empty() && partition.is_none() {
        return ahc(x, threshold, min, max);
    }
    let n = x.len();
    let mut distances = vec![vec![None; n]; n];
    let mut queue = BinaryHeap::new();
    for (a, row) in x.iter().enumerate() {
        for b in a + 1..n {
            if partition.is_some_and(|p| p[a] != p[b]) {
                continue;
            }
            let d = 1.0 - cosine(row, &x[b]);
            distances[a][b] = Some(d);
            distances[b][a] = Some(d);
            queue.push(Reverse((d.to_bits(), a, b)));
        }
    }
    for &(a, b) in conflicts {
        distances[a][b] = None;
        distances[b][a] = None;
    }
    let mut parent: Vec<_> = (0..n).collect();
    let mut sizes = vec![1usize; n];
    let mut count = n;
    while let Some(Reverse((bits, a, b))) = queue.pop() {
        let d = f64::from_bits(bits);
        if sizes[a] == 0 || sizes[b] == 0 || distances[a][b] != Some(d) {
            continue;
        }
        if count <= min || (count <= max && d > threshold) {
            break;
        }
        for c in 0..n {
            if c == a || c == b || sizes[c] == 0 {
                continue;
            }
            // A forbidden edge survives every merge, rather than being diluted
            // by the distances of other cluster members.
            let merged = distances[a][c].zip(distances[b][c]).map(|(da, db)| {
                (da * sizes[a] as f64 + db * sizes[b] as f64) / (sizes[a] + sizes[b]) as f64
            });
            distances[a][c] = merged;
            distances[c][a] = merged;
            if let Some(value) = merged {
                queue.push(Reverse((value.to_bits(), a.min(c), a.max(c))));
            }
        }
        parent[b] = a;
        sizes[a] += sizes[b];
        sizes[b] = 0;
        count -= 1;
    }
    for i in 0..n {
        let mut root = parent[i];
        while parent[root] != root {
            root = parent[root];
        }
        parent[i] = root;
    }
    parent
}

/// Rank cosine neighbors once, excluding self. Ties follow input order.
fn neighbors(x: &[&[f64]]) -> Vec<Vec<usize>> {
    x.iter()
        .enumerate()
        .map(|(i, row)| {
            let mut ranked: Vec<_> = x
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(j, other)| (j, cosine(row, other)))
                .collect();
            ranked.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            ranked.into_iter().map(|(j, _)| j).collect()
        })
        .collect()
}

// Research benchmark convention: p includes the self neighbor, which is removed
// from the graph; symmetrize binary affinities by averaging and use D - A.
fn laplacian(order: &[Vec<usize>], p: usize) -> DMatrix<f64> {
    let n = order.len();
    let mut lap = DMatrix::zeros(n, n);
    for (i, row) in order.iter().enumerate() {
        for &j in row.iter().take(p - 1) {
            lap[(i, j)] -= 0.5;
            lap[(j, i)] -= 0.5;
            lap[(i, i)] += 0.5;
            lap[(j, j)] += 0.5;
        }
    }
    lap
}

fn spectral_embedding_rows(
    eigenvectors: &DMatrix<f64>,
    columns: &[usize],
    k: usize,
) -> Vec<Vec<f64>> {
    (0..eigenvectors.nrows())
        .map(|i| columns[..k].iter().map(|&j| eigenvectors[(i, j)]).collect())
        .collect()
}

fn spectral(x: &[Vec<f64>], min: usize, max: usize) -> Vec<usize> {
    let n = x.len();
    // Match the benchmark's deterministic, uniformly spaced NME subsample.
    let m = n.min(512);
    let sample: Vec<_> = (0..m)
        .map(|i| x[i * (n - 1) / (m - 1)].as_slice())
        .collect();
    let order = neighbors(&sample);
    let p_max = (m / 4).max(2);
    let mut best = (f64::INFINITY, min.min(m - 1), 2);
    let mut previous = 0;
    for i in 0..30 {
        let p = 2 + i * (p_max - 2) / 29;
        if p == previous {
            continue;
        }
        previous = p;
        let mut eigenvalues = laplacian(&order, p)
            .symmetric_eigenvalues()
            .as_slice()
            .to_vec();
        eigenvalues.sort_unstable_by(f64::total_cmp);
        let last = eigenvalues[m - 1].max(1e-12);
        let mut gap = 0.0;
        let mut k_star = min.min(m - 1);
        for k in min.min(m - 1)..=max.min(m - 1) {
            let g = (eigenvalues[k] - eigenvalues[k - 1]) / last;
            if g > gap {
                gap = g;
                k_star = k;
            }
        }
        let objective = (p as f64 / m as f64) / (gap + 1e-12);
        if objective < best.0 {
            best = (objective, k_star, p);
        }
    }
    let k = best.1.max(min).min(max);
    if k == 1 {
        return vec![0; n];
    }
    if k == n {
        return (0..n).collect();
    }
    let p = (n * best.2).div_ceil(m).clamp(2, n);
    let lap = if n == m {
        laplacian(&order, p)
    } else {
        let full: Vec<_> = x.iter().map(Vec::as_slice).collect();
        laplacian(&neighbors(&full), p)
    };
    let eigen = SymmetricEigen::new(lap);
    let mut columns: Vec<_> = (0..n).collect();
    columns.sort_unstable_by(|&a, &b| {
        eigen.eigenvalues[a]
            .total_cmp(&eigen.eigenvalues[b])
            .then(a.cmp(&b))
    });
    // Park et al. (2019) NME-SC passes the lowest-k unnormalized Laplacian
    // eigenvectors directly to k-means without per-row L2 normalization.
    let rows = spectral_embedding_rows(&eigen.eigenvectors, &columns, k);
    kmeans(&rows, k)
}

fn squared_distance(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(a, b)| (a - b).powi(2)).sum()
}

// SplitMix64, fixed seeds for reproducible k-means++ restarts without ambient RNG.
fn random_unit(state: &mut u64) -> f64 {
    *state = state.wrapping_add(0x9e3779b97f4a7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    ((z ^ (z >> 31)) >> 11) as f64 / (1_u64 << 53) as f64
}

fn kmeans(x: &[Vec<f64>], k: usize) -> Vec<usize> {
    let n = x.len();
    let dim = x[0].len();
    let mut best = (f64::INFINITY, Vec::new());
    for seed in 0..10 {
        let mut state = seed;
        let mut centers = vec![x[(random_unit(&mut state) * n as f64) as usize].clone()];
        let mut weights = vec![f64::INFINITY; n];
        while centers.len() < k {
            let center = centers.last().expect("initial center");
            for (weight, row) in weights.iter_mut().zip(x) {
                *weight = weight.min(squared_distance(row, center));
            }
            let mut target = random_unit(&mut state) * weights.iter().sum::<f64>();
            let index = weights
                .iter()
                .position(|&w| {
                    target -= w;
                    target < 0.0
                })
                .unwrap_or_else(|| {
                    weights
                        .iter()
                        .enumerate()
                        .max_by(|a, b| a.1.total_cmp(b.1))
                        .expect("nonempty")
                        .0
                });
            centers.push(x[index].clone());
        }
        let mut labels = vec![usize::MAX; n];
        let mut counts = vec![0; k];
        let mut residuals = vec![0.0; n];
        for _ in 0..100 {
            counts.fill(0);
            let mut changed = false;
            for (i, row) in x.iter().enumerate() {
                let (label, distance) = centers
                    .iter()
                    .enumerate()
                    .map(|(j, c)| (j, squared_distance(row, c)))
                    .min_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)))
                    .expect("centers");
                changed |= labels[i] != label;
                labels[i] = label;
                residuals[i] = distance;
                counts[label] += 1;
            }
            for empty in 0..k {
                if counts[empty] != 0 {
                    continue;
                }
                // Preserve k nonempty clusters even for duplicate spectral rows.
                let i = (0..n)
                    .filter(|&i| counts[labels[i]] > 1)
                    .max_by(|&a, &b| residuals[a].total_cmp(&residuals[b]).then(b.cmp(&a)))
                    .expect("n >= k");
                counts[labels[i]] -= 1;
                labels[i] = empty;
                counts[empty] = 1;
                changed = true;
            }
            if !changed {
                break;
            }
            centers.iter_mut().for_each(|c| c.fill(0.0));
            for (row, &label) in x.iter().zip(&labels) {
                for (sum, value) in centers[label].iter_mut().zip(row) {
                    *sum += value;
                }
            }
            for (center, &count) in centers.iter_mut().zip(&counts) {
                for value in center.iter_mut().take(dim) {
                    *value /= count as f64;
                }
            }
        }
        let loss = x
            .iter()
            .zip(&labels)
            .map(|(row, &label)| squared_distance(row, &centers[label]))
            .sum::<f64>();
        if loss < best.0 {
            best = (loss, labels);
        }
    }
    best.1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn config(algorithm: ClusteringAlgorithm, dim: usize) -> ClustererConfig {
        ClustererConfig {
            algorithm,
            distance_threshold: if dim == 192 { 0.70 } else { 0.75 },
            ..Default::default()
        }
    }

    fn fixture(dim: usize, speakers: usize, base: usize) -> (Vec<Vec<f32>>, Vec<Option<usize>>) {
        let mut rng = 23;
        let mut embeddings = Vec::new();
        let mut labels = Vec::new();
        // Match the benchmark's 60/40 two-speaker split and 50% dominant
        // speaker for three or more. Opposite noisy embeddings stress complete linkage.
        let dominant = match speakers {
            1 => 2 * base,
            2 => 3 * base / 2,
            _ => (speakers - 1) * base,
        };
        for i in 0..dominant {
            for speaker in 0..speakers {
                if speaker != 0 && i >= base {
                    continue;
                }
                let mut noise = vec![0.0; dim];
                if i < 2 {
                    noise[speakers + speaker] = if i == 0 { 1.0 } else { -1.0 };
                } else {
                    for v in &mut noise[2 * speakers..] {
                        *v = (random_unit(&mut rng) * 2.0 - 1.0) as f32;
                    }
                    let norm = noise.iter().map(|&x| x * x).sum::<f32>().sqrt();
                    noise.iter_mut().for_each(|v| *v /= norm);
                }
                noise.iter_mut().for_each(|v| *v *= 0.6);
                noise[speaker] = 0.8;
                embeddings.push(noise);
                labels.push(Some(speaker));
            }
        }
        (embeddings, labels)
    }

    fn count(labels: &[Option<usize>]) -> usize {
        labels.iter().flatten().collect::<BTreeSet<_>>().len()
    }

    #[test]
    fn both_algorithms_recover_imbalanced_speaker_fixtures() {
        for dim in [192, 512] {
            for speakers in [1, 2, 3, 4, 6] {
                let (embeddings, expected) = fixture(dim, speakers, 12);
                for algorithm in [
                    ClusteringAlgorithm::AverageLinkage,
                    ClusteringAlgorithm::NmeSpectral,
                ] {
                    let result = cluster_embeddings(&embeddings, config(algorithm, dim));
                    assert_eq!(
                        count(&result),
                        speakers,
                        "{algorithm:?} {dim}d {speakers} speakers"
                    );
                    assert_eq!(result, expected, "{algorithm:?} {dim}d {speakers} speakers");
                    assert_eq!(
                        result,
                        cluster_embeddings(&embeddings, config(algorithm, dim))
                    );
                }
                let n = embeddings.len();
                let mut distances = Vec::new();
                for (i, a) in embeddings.iter().enumerate() {
                    distances.extend(embeddings[i + 1..].iter().map(|b| {
                        1.0 - a
                            .iter()
                            .zip(b)
                            .map(|(&x, &y)| f64::from(x) * f64::from(y))
                            .sum::<f64>()
                    }));
                }
                let complete = linkage(&mut distances, n, Method::Complete);
                let count = n - complete
                    .steps()
                    .iter()
                    .take_while(|step| step.dissimilarity <= 0.5)
                    .count();
                assert!(
                    count > speakers,
                    "old complete-linkage cut must over-split fixture"
                );
            }
        }
    }

    #[test]
    fn invalid_embeddings_abstain_and_small_inputs_are_stable() {
        for algorithm in [
            ClusteringAlgorithm::AverageLinkage,
            ClusteringAlgorithm::NmeSpectral,
        ] {
            let config = config(algorithm, 192);
            assert_eq!(cluster_embeddings(&[], config), vec![]);
            assert_eq!(cluster_embeddings(&[vec![1.0, 0.0]], config), vec![Some(0)]);
            assert_eq!(
                cluster_embeddings(&[vec![1.0, 0.0], vec![5.0, 0.0]], config),
                vec![Some(0); 2]
            );
            assert_eq!(
                cluster_embeddings(&[vec![1.0, 0.0], vec![-1.0, 0.0]], config),
                vec![Some(0), Some(1)]
            );
            let invalid = vec![
                vec![],
                vec![0.0, 0.0],
                vec![f32::NAN, 1.0],
                vec![f32::INFINITY, 0.0],
            ];
            assert_eq!(cluster_embeddings(&invalid, config), vec![None; 4]);
            let mut mixed = invalid;
            mixed.extend([
                vec![0.0, f32::MAX],
                vec![1.0],
                vec![0.0, f32::MIN_POSITIVE],
                vec![f32::MAX, 0.0],
            ]);
            assert_eq!(
                cluster_embeddings(&mixed, config),
                vec![None, None, None, None, Some(0), None, Some(0), Some(1)]
            );
            let identical = vec![vec![3.0, 4.0]; 8];
            assert_eq!(cluster_embeddings(&identical, config), vec![Some(0); 8]);
        }
    }

    #[test]
    fn configurable_cluster_bounds_and_distance_cut() {
        let (x, _) = fixture(192, 4, 10);
        for algorithm in [
            ClusteringAlgorithm::AverageLinkage,
            ClusteringAlgorithm::NmeSpectral,
        ] {
            let mut config = config(algorithm, 192);
            config.max_clusters = Some(1);
            assert_eq!(cluster_embeddings(&x, config), vec![Some(0); x.len()]);
            config.max_clusters = Some(2);
            config.min_clusters = Some(3);
            assert_eq!(count(&cluster_embeddings(&x, config)), 2);
            config.max_clusters = Some(6);
            config.min_clusters = Some(6);
            assert_eq!(count(&cluster_embeddings(&x, config)), 6);
        }
        let mut config = ClustererConfig {
            distance_threshold: 0.1,
            ..Default::default()
        };
        let y = vec![vec![1.0, 0.0], vec![0.8, 0.6]];
        assert_eq!(cluster_embeddings(&y, config), vec![Some(0), Some(1)]);
        config.distance_threshold = 0.3;
        assert_eq!(cluster_embeddings(&y, config), vec![Some(0), Some(0)]);
    }

    #[test]
    fn two_hundred_embeddings_recover_speakers() {
        let (x, expected) = fixture(192, 4, 35);
        for algorithm in [
            ClusteringAlgorithm::AverageLinkage,
            ClusteringAlgorithm::NmeSpectral,
        ] {
            let start = std::time::Instant::now();
            let result = cluster_embeddings(&x, config(algorithm, 192));
            eprintln!(
                "{algorithm:?}: {} embeddings in {:?}",
                x.len(),
                start.elapsed()
            );
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn spectral_rows_preserve_raw_eigenvector_scale() {
        // Two points on the same ray with different magnitudes must remain
        // distinct in raw eigenvector coordinates; per-row L2 normalization
        // would collapse both to [1.0, 0.0].
        let eigenvectors = DMatrix::from_row_slice(3, 2, &[1.0, 0.0, 4.0, 0.0, 0.0, 2.0]);
        let rows = spectral_embedding_rows(&eigenvectors, &[0, 1], 2);
        assert_eq!(rows, vec![vec![1.0, 0.0], vec![4.0, 0.0], vec![0.0, 2.0]]);
    }
}
