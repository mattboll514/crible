// SPDX-License-Identifier: Apache-2.0

//! Binary scan of the pool: the top-N passages by Hamming distance.
//!
//! References: `docs/phases/P4-recherche-rapide.md` (`SCANNER-POOL-BINAIRE`),
//! `docs/03-recherche.md` ("Branche dense", strategy BINARY and "Parallélisme"),
//! ADR-0004 (bit `i` is 1 when `x_i > 0`), ADR-0069 (the `codes.bin` layout),
//! ADR-0070 (the runtime dispatch of the kernels), ADR-0081 (a single traversal
//! of the scan) and ADR-0082 (the segment cursor).
//!
//! # What the scan computes
//!
//! A binary code is `ceil(dims / 64)` little-endian words. The distance between
//! the query code and the code of a passage is the Hamming distance, that is
//! the popcount of their exclusive or. [`top_k`] returns the `n` passages of the
//! pool with the smallest distance, sorted by ascending distance and, at equal
//! distance, by ascending internal identifier. That order is total, so the
//! answer never depends on the partitioning of the scan.
//!
//! The codes are read from [`Snapshot::codes_of`], the copy the snapshot holds
//! in RAM (`QUANTIFIER-BINAIRE`), never from a segment reader: a second copy
//! would cost 0.82 GB at the scale of the pilot project.
//!
//! # A single traversal
//!
//! The scan walks the sorted iterator of the pool bitmap and reads the code of
//! each live identifier. `docs/03-recherche.md` describes that single traversal,
//! and ADR-0071's density rule is gone: MES-02 measured the sparse walk against
//! the dense one on every point of its campaign, and the sparse walk won or tied
//! throughout (ADR-0081). Keeping a second traversal for a gain no measurement
//! shows would be code without a figure. The single traversal changes nothing in
//! the answer; the tests compare it to a full sort.
//!
//! The segment of a passage comes from a cursor that advances with the sorted
//! identifiers (`SegmentCursor`, ADR-0081 decision 2, ADR-0082 decision 1).
//! The former lookup cost a binary search in the segment table per live
//! passage — 0.93 to 1.03 ns per passage at 100 segments, measured in MES-02 —
//! and the cursor pays one step per segment instead: it is positioned once per
//! window, with a binary search, then only moves forward.
//!
//! # Parallelism and the kernel
//!
//! The pool is cut into contiguous windows of internal identifiers, one per
//! rayon worker (`crate::dense::windows`, the same partitioning as the exact
//! strategy). Each window keeps its own bounded heap and the heaps are merged
//! at the end. The Hamming implementation is resolved **once** per scan, through
//! [`crate::kernels::hamming_function`]: the runtime dispatch would otherwise
//! cost about 40 % of a 12-word Hamming, once per passage (`NOYAUX-SIMD`,
//! `benches/kernels.rs`).
//!
//! # Malformed inputs
//!
//! The query code must carry exactly `ceil(dims / 64)` words: the kernels apply
//! a common-prefix rule for slices of different lengths, so a shorter or longer
//! code would silently compare a truncated or padded distance
//! ([`ErrorCode::InvalidRequest`]). A segment whose code array does not hold
//! `count × words` words is a corruption of the epoch
//! ([`ErrorCode::Internal`]), as is a pool identifier that no segment covers.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};

use crible_core::error::{CribleError, ErrorCode};
use crible_core::ids::Iid;
use crible_store::codes::words_per_code;
use crible_store::generation::Snapshot;
use rayon::prelude::*;
use roaring::RoaringBitmap;

use super::windows;
use crate::kernels;
use crate::pool::Pool;

/// One candidate of the binary scan: a passage and its Hamming distance.
///
/// The order is the one of the answer: ascending distance, then ascending
/// internal identifier. A candidate never leaves the engine: the rescoring
/// step (`RESCORER-FP16`) turns it into a scored passage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    /// Internal identifier of the passage.
    pub iid: Iid,
    /// Number of bits that differ between the query code and the passage code.
    pub distance: u64,
}

impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        // Greater is better: a smaller distance wins, and at equal distance a
        // smaller identifier wins. A window wraps its heap in `Reverse`, so the
        // top of the heap is the candidate that `pop` removes first.
        self.distance
            .cmp(&other.distance)
            .reverse()
            .then_with(|| other.iid.get().cmp(&self.iid.get()))
    }
}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Returns the `n` passages of `pool` with the smallest Hamming distance to
/// `query_code`, sorted by ascending distance then ascending internal
/// identifier.
///
/// `query_code` holds the code of the query, quantized as a passage code is
/// (bit `i` is 1 when `x_i > 0`, ADR-0004). An empty pool, or `n == 0`, returns
/// no candidate and no error. An `n` above the pool size returns the whole
/// pool. A generation without a segment has no dimensionality to compare
/// against; its pool is necessarily empty, so the call returns no candidate.
///
/// The scan runs on the rayon pool installed by the caller
/// ([`crate::scan_pool::ScanPool`] in production), never on the tokio threads.
pub fn top_k(
    snapshot: &Snapshot,
    pool: &Pool,
    query_code: &[u64],
    n: usize,
) -> Result<Vec<Candidate>, CribleError> {
    let segments = prepare(snapshot, pool, query_code)?;
    if n == 0 || pool.is_empty() {
        return Ok(Vec::new());
    }
    scan(&segments, pool.bitmap(), pool.len(), query_code, n)
}

/// Binary codes of one segment, checked once per scan.
#[derive(Debug)]
struct SegmentCodes<'a> {
    /// Internal identifier of the first code.
    iid_start: u32,
    /// Number of codes.
    count: u32,
    /// Codes of the segment, `count × words` words, in identifier order.
    codes: &'a [u64],
}

impl SegmentCodes<'_> {
    /// First identifier the segment does **not** hold.
    fn end(&self) -> u64 {
        u64::from(self.iid_start) + u64::from(self.count)
    }

    /// Code of `iid`, or `None` when the segment does not hold it.
    fn code(&self, iid: u32, words: usize) -> Option<&[u64]> {
        let offset = usize::try_from(iid.checked_sub(self.iid_start)?).ok()?;
        let begin = offset.checked_mul(words)?;
        let end = begin.checked_add(words)?;
        self.codes.get(begin..end)
    }
}

/// Reads and checks the code arrays of the generation.
///
/// The query length is checked even when the pool is empty, as the exact
/// strategy does: a malformed request is refused whatever the filter keeps.
fn prepare<'a>(
    snapshot: &'a Snapshot,
    pool: &Pool,
    query_code: &[u64],
) -> Result<Vec<SegmentCodes<'a>>, CribleError> {
    let metas = snapshot.segments();
    let Some(first) = metas.first() else {
        if pool.is_empty() {
            return Ok(Vec::new());
        }
        return Err(internal(
            "the generation holds no segment, yet its pool is not empty",
        ));
    };
    let words = words_per_code(first.dims);
    if words == 0 {
        return Err(internal(format!(
            "segment '{}' declares zero dimensions, so no binary code exists",
            first.segment_id
        )));
    }
    if query_code.len() != words {
        return Err(CribleError::new(
            ErrorCode::InvalidRequest,
            format!(
                "the query code holds {} words where the index holds {} dimensions ({} words)",
                query_code.len(),
                first.dims,
                words
            ),
        ));
    }
    let mut segments = Vec::with_capacity(metas.len());
    for meta in metas {
        if meta.dims != first.dims {
            return Err(internal(format!(
                "segment '{}' holds {} dimensions where segment '{}' holds {}",
                meta.segment_id, meta.dims, first.segment_id, first.dims
            )));
        }
        let codes = snapshot.codes_of(&meta.segment_id).ok_or_else(|| {
            internal(format!(
                "the snapshot holds no binary code for segment '{}'",
                meta.segment_id
            ))
        })?;
        let expected = usize::try_from(meta.count)
            .ok()
            .and_then(|count| count.checked_mul(words))
            .ok_or_else(|| {
                internal(format!(
                    "segment '{}' declares more binary codes than this platform can address",
                    meta.segment_id
                ))
            })?;
        if codes.len() != expected {
            return Err(internal(format!(
                "segment '{}' holds {} code words where {} dimensions and {} codes require {}",
                meta.segment_id,
                codes.len(),
                meta.dims,
                meta.count,
                expected
            )));
        }
        segments.push(SegmentCodes {
            iid_start: meta.iid_start.get(),
            count: meta.count,
            codes,
        });
    }
    Ok(segments)
}

/// Segment holding the identifiers of one window, followed by a cursor.
///
/// The identifiers of a window arrive in ascending order from the pool bitmap,
/// and so do the segments, so a cursor that only moves forward answers in O(1)
/// amortised per identifier, where a binary search per identifier cost 0.93 to
/// 1.03 ns per live passage at 100 segments (MES-02). The cursor is positioned
/// once per window, with a binary search; after that it never moves backwards
/// (ADR-0081, decision 2; ADR-0082, decision 1).
struct SegmentCursor<'a> {
    /// Codes of the generation, sorted by first identifier.
    segments: &'a [SegmentCodes<'a>],
    /// Segment the cursor has reached, `None` when it is past the last one.
    position: Option<usize>,
}

impl<'a> SegmentCursor<'a> {
    /// Positions the cursor for the first identifier of a window.
    ///
    /// This is the only binary search of the window: the cursor starts on the
    /// last segment that begins at or before `iid`, or before the first segment
    /// when none does. A monotonic caller must then offer the identifiers in
    /// ascending order, which the pool bitmap iterator does.
    fn before(segments: &'a [SegmentCodes<'a>], iid: u32) -> Self {
        let position = segments
            .partition_point(|segment| segment.iid_start <= iid)
            .checked_sub(1);
        Self { segments, position }
    }

    /// Segment holding `iid`, or the corruption error when none does.
    ///
    /// The cursor advances only over segments that ended before `iid`, so a
    /// caller offering ascending identifiers pays one step per segment. An
    /// identifier in a gap between two segments, or past the last one, is
    /// refused with the same error as the segment table being wrong.
    fn segment_of(&mut self, iid: u32) -> Result<&'a SegmentCodes<'a>, CribleError> {
        let segments = self.segments;
        loop {
            let index = self.position.ok_or_else(uncovered)?;
            let segment = &segments[index];
            if u64::from(iid) < segment.end() {
                return if u64::from(iid) >= u64::from(segment.iid_start) {
                    Ok(segment)
                } else {
                    Err(uncovered())
                };
            }
            self.position = index.checked_add(1).filter(|next| *next < segments.len());
        }
    }
}

/// Rank of each passage of `targets` in the order of the binary selection.
///
/// The rank is the position the passage would take in the list [`top_k`]
/// builds with `n` equal to the pool size: ascending distance, then ascending
/// internal identifier. The identifiers stay inside the engine; only the rank
/// leaves it (INV-01). It is independent of the number of candidates a query
/// keeps, which is what `dense.binary_rank` of ADR-0123, decision 5, reports.
///
/// The scan computes a histogram of the distances and, for the distances the
/// targets take, the identifiers that share one: the tie-break then counts the
/// identifiers that precede a target, without materialising the whole ranking.
/// A target outside the pool has no rank and is absent from the result.
pub(crate) fn ranks(
    snapshot: &Snapshot,
    pool: &Pool,
    query_code: &[u64],
    targets: &[Iid],
) -> Result<HashMap<Iid, u32>, CribleError> {
    let segments = prepare(snapshot, pool, query_code)?;
    if pool.is_empty() || targets.is_empty() {
        return Ok(HashMap::new());
    }
    let mut wanted: Vec<(Iid, u64)> = Vec::new();
    // One slot per possible distance: the scan then tests a target distance in
    // constant time instead of scanning the list per passage.
    let mut distances = vec![false; query_code.len() * 64 + 1];
    for target in targets {
        if !pool.bitmap().contains(target.get()) {
            continue;
        }
        let code = code_of(&segments, *target, query_code.len())?;
        let distance = (kernels::hamming_function())(query_code, code);
        if let Ok(slot) = usize::try_from(distance)
            && let Some(wanted_distance) = distances.get_mut(slot)
        {
            *wanted_distance = true;
        }
        wanted.push((*target, distance));
    }
    if wanted.is_empty() {
        return Ok(HashMap::new());
    }
    let scan = Scan {
        segments: &segments,
        words: query_code.len(),
        query_code,
        n: 0,
        hamming: kernels::hamming_function(),
    };
    let ranges = windows(
        pool.bitmap(),
        pool.len(),
        rayon::current_num_threads().max(1),
    );
    let buckets: Vec<DistanceBucket> = ranges
        .par_iter()
        .map(|&(from, to)| scan.bucket(pool.bitmap(), from, to, &distances))
        .collect::<Result<Vec<_>, CribleError>>()?;

    let mut histogram: Vec<u64> = Vec::new();
    let mut shared: Vec<(u32, u64)> = Vec::new();
    for bucket in buckets {
        if histogram.len() < bucket.histogram.len() {
            histogram.resize(bucket.histogram.len(), 0);
        }
        for (distance, count) in bucket.histogram.iter().enumerate() {
            histogram[distance] += count;
        }
        shared.extend(bucket.shared);
    }

    let mut ranks: HashMap<Iid, u32> = HashMap::with_capacity(wanted.len());
    for (iid, distance) in wanted {
        let position = usize::try_from(distance)
            .map_err(|_| internal("a Hamming distance does not fit the histogram of the scan"))?;
        let before: u64 = histogram.get(..position).unwrap_or_default().iter().sum();
        // The windows are contiguous in ascending identifier order, so `shared`
        // is already sorted by identifier and the tie-break is a count.
        let tied = shared
            .iter()
            .filter(|(candidate, tied_distance)| {
                *tied_distance == distance && *candidate < iid.get()
            })
            .count();
        let rank = before
            .saturating_add(u64::try_from(tied).unwrap_or(u64::MAX))
            .saturating_add(1);
        ranks.insert(iid, u32::try_from(rank).unwrap_or(u32::MAX));
    }
    Ok(ranks)
}

/// One window of the rank scan: its distance histogram and the identifiers that
/// share a distance a target takes.
struct DistanceBucket {
    /// Number of pool passages per distance, indexed by distance.
    histogram: Vec<u64>,
    /// `(identifier, distance)` of the passages whose distance is a target one,
    /// in ascending identifier order.
    shared: Vec<(u32, u64)>,
}

/// Code of a passage of the generation, or the corruption error when no segment
/// covers it.
fn code_of<'a>(
    segments: &'a [SegmentCodes<'a>],
    iid: Iid,
    words: usize,
) -> Result<&'a [u64], CribleError> {
    let segment = segments
        .iter()
        .find(|segment| {
            u64::from(iid.get()) >= u64::from(segment.iid_start)
                && u64::from(iid.get()) < segment.end()
        })
        .ok_or_else(uncovered)?;
    segment
        .code(iid.get(), words)
        .ok_or_else(|| internal("a live passage has no binary code in the generation"))
}

/// Runs the scan over the windows of the pool, then merges the window heaps.
fn scan(
    segments: &[SegmentCodes<'_>],
    pool: &RoaringBitmap,
    pool_len: u32,
    query_code: &[u64],
    n: usize,
) -> Result<Vec<Candidate>, CribleError> {
    let scan = Scan {
        segments,
        words: query_code.len(),
        query_code,
        n,
        hamming: kernels::hamming_function(),
    };
    let ranges = windows(pool, pool_len, rayon::current_num_threads().max(1));
    let heaps: Vec<Vec<Candidate>> = ranges
        .par_iter()
        .map(|&(from, to)| scan.window(pool, from, to))
        .collect::<Result<Vec<_>, CribleError>>()?;

    let mut candidates: Vec<Candidate> = heaps.into_iter().flatten().collect();
    // Best first: `Candidate::cmp` orders a smaller distance as greater.
    candidates.sort_unstable_by(|left, right| right.cmp(left));
    candidates.truncate(n);
    Ok(candidates)
}

/// State shared by every window of one scan.
struct Scan<'a> {
    /// Codes of the generation, sorted by first identifier.
    segments: &'a [SegmentCodes<'a>],
    /// Words per code.
    words: usize,
    /// Code of the query.
    query_code: &'a [u64],
    /// Number of candidates kept per window.
    n: usize,
    /// Hamming implementation, resolved once for the scan.
    hamming: fn(&[u64], &[u64]) -> u64,
}

impl<'a> Scan<'a> {
    /// Scans one window `from..=to` and returns its best `n` candidates.
    fn window(
        &self,
        pool: &RoaringBitmap,
        from: u32,
        to: u32,
    ) -> Result<Vec<Candidate>, CribleError> {
        let mut heap = BinaryHeap::with_capacity(
            self.n
                .min(usize::try_from(pool.len()).unwrap_or(usize::MAX)),
        );
        self.walk_window(pool, from, to, |iid, distance| {
            offer(&mut heap, distance, iid, self.n);
        })?;
        Ok(heap
            .into_iter()
            .map(|Reverse(candidate)| candidate)
            .collect())
    }

    /// Walks the pool bitmap of the window and hands each live identifier and
    /// its distance to `visit`, following the segments with a cursor.
    fn walk_window(
        &self,
        pool: &RoaringBitmap,
        from: u32,
        to: u32,
        mut visit: impl FnMut(u32, u64),
    ) -> Result<(), CribleError> {
        let mut live = pool.iter();
        live.advance_to(from);
        let mut cursor = SegmentCursor::before(self.segments, from);
        for iid in live {
            if iid > to {
                break;
            }
            let segment = cursor.segment_of(iid)?;
            let code = segment
                .code(iid, self.words)
                .ok_or_else(|| internal("a live passage has no binary code in the generation"))?;
            visit(iid, self.distance(code));
        }
        Ok(())
    }

    /// Walks one window for the rank scan: counts the distances and keeps the
    /// identifiers that share a distance of `wanted`, a lookup table indexed by
    /// distance.
    fn bucket(
        &self,
        pool: &RoaringBitmap,
        from: u32,
        to: u32,
        wanted: &[bool],
    ) -> Result<DistanceBucket, CribleError> {
        let mut bucket = DistanceBucket {
            histogram: vec![0; self.words * 64 + 1],
            shared: Vec::new(),
        };
        self.walk_window(pool, from, to, |iid, distance| {
            if let Some(slot) = bucket.histogram.get_mut(distance as usize) {
                *slot += 1;
            }
            if usize::try_from(distance)
                .ok()
                .and_then(|slot| wanted.get(slot))
                .copied()
                .unwrap_or(false)
            {
                bucket.shared.push((iid, distance));
            }
        })?;
        Ok(bucket)
    }

    /// Distance between the query code and one passage code.
    fn distance(&self, code: &[u64]) -> u64 {
        (self.hamming)(self.query_code, code)
    }
}

/// Offers one candidate to a bounded max-heap of at most `n` candidates.
///
/// A candidate strictly worse than the current worst cannot enter, and is
/// dropped without a push. An equal candidate is offered: it may still win the
/// identifier tie-break, and the push-then-pop keeps exactly the same set either
/// way.
fn offer(heap: &mut BinaryHeap<Reverse<Candidate>>, distance: u64, iid: u32, n: usize) {
    let candidate = Candidate {
        iid: Iid::new(iid),
        distance,
    };
    if heap.len() == n
        && let Some(worst) = heap.peek()
        && candidate.cmp(&worst.0) == Ordering::Less
    {
        return;
    }
    heap.push(Reverse(candidate));
    if heap.len() > n {
        heap.pop();
    }
}

/// Error raised when the structures of the epoch contradict each other.
fn internal(message: impl Into<String>) -> CribleError {
    CribleError::new(ErrorCode::Internal, message)
}

/// Error raised when the pool holds an identifier no segment of the generation
/// covers: a gap between two segments, or an identifier past the last one.
fn uncovered() -> CribleError {
    internal("the pool holds an identifier that no segment of the generation covers")
}

#[cfg(test)]
mod tests {
    use super::{Candidate, Scan, SegmentCodes, SegmentCursor, scan};
    use roaring::RoaringBitmap;

    /// Deterministic generator, so a failing case is reproducible.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }
    }

    /// Dimensions of the unit tests: three words per code.
    const DIMS: u32 = 130;

    /// Three segments of 100 codes each, filled with pseudo-random bits.
    fn segments() -> (Vec<u64>, Vec<u64>, Vec<u64>) {
        let mut generator = Lcg(7);
        let words = 3;
        let mut fill = || (0..300 * words).map(|_| generator.next()).collect();
        (fill(), fill(), fill())
    }

    fn build<'a>(a: &'a [u64], b: &'a [u64], c: &'a [u64]) -> Vec<SegmentCodes<'a>> {
        let words = super::words_per_code(DIMS);
        vec![
            SegmentCodes {
                iid_start: 0,
                count: 100,
                codes: &a[..100 * words],
            },
            SegmentCodes {
                iid_start: 100,
                count: 100,
                codes: &b[..100 * words],
            },
            SegmentCodes {
                iid_start: 200,
                count: 100,
                codes: &c[..100 * words],
            },
        ]
    }

    /// Two segments that do not tile the identifier space: `0..100` and
    /// `150..250`. Nothing covers `100..150`, a shape `Snapshot` does not
    /// forbid even though the store never produces it in normal operation.
    fn build_with_gap<'a>(a: &'a [u64], b: &'a [u64]) -> Vec<SegmentCodes<'a>> {
        let words = super::words_per_code(DIMS);
        vec![
            SegmentCodes {
                iid_start: 0,
                count: 100,
                codes: &a[..100 * words],
            },
            SegmentCodes {
                iid_start: 150,
                count: 100,
                codes: &b[..100 * words],
            },
        ]
    }

    /// Five segments of 1, 3, 64, 1,000 and 7 codes, filled with
    /// pseudo-random bits: the identifier ranges `0..1`, `1..4`, `4..68`,
    /// `68..1_068` and `1_068..1_075`.
    fn build_unequal<'a>(codes: &'a [u64]) -> Vec<SegmentCodes<'a>> {
        const SIZES: [u32; 5] = [1, 3, 64, 1_000, 7];
        let width = super::words_per_code(DIMS);
        let mut segments = Vec::with_capacity(SIZES.len());
        let mut start = 0_u32;
        let mut offset = 0_usize;
        for count in SIZES {
            let end = offset + usize::try_from(count).unwrap_or(0) * width;
            segments.push(SegmentCodes {
                iid_start: start,
                count,
                codes: &codes[offset..end],
            });
            start += count;
            offset = end;
        }
        segments
    }

    /// Full sort by Hamming distance: the oracle of the scan.
    fn brute_force(
        segments: &[SegmentCodes<'_>],
        pool: &RoaringBitmap,
        query_code: &[u64],
        n: usize,
    ) -> Vec<Candidate> {
        let words = query_code.len();
        let mut candidates: Vec<Candidate> = pool
            .iter()
            .filter_map(|iid| {
                let segment = segments.iter().find(|segment| {
                    u64::from(iid) >= u64::from(segment.iid_start) && u64::from(iid) < segment.end()
                })?;
                let code = segment.code(iid, words)?;
                let distance = query_code
                    .iter()
                    .zip(code)
                    .map(|(left, right)| u64::from((left ^ right).count_ones()))
                    .sum();
                Some(Candidate {
                    iid: crible_core::ids::Iid::new(iid),
                    distance,
                })
            })
            .collect();
        candidates.sort_unstable_by(|left, right| right.cmp(left));
        candidates.truncate(n);
        candidates
    }

    /// Pools of every density: full, half, sparse and a single identifier.
    fn pools() -> Vec<RoaringBitmap> {
        let full: RoaringBitmap = (0..300).collect();
        let half: RoaringBitmap = (0..300).filter(|iid| iid % 2 == 0).collect();
        let sparse: RoaringBitmap = (0..300).filter(|iid| iid % 37 == 0).collect();
        let one: RoaringBitmap = std::iter::once(123).collect();
        vec![full, half, sparse, one, RoaringBitmap::new()]
    }

    #[test]
    fn the_scan_agrees_with_a_full_sort() {
        let (a, b, c) = segments();
        let segments = build(&a, &b, &c);
        let mut generator = Lcg(11);
        let query_code: Vec<u64> = (0..3).map(|_| generator.next()).collect();

        for pool in pools() {
            let pool_len = u32::try_from(pool.len()).unwrap_or(u32::MAX);
            let expected = brute_force(&segments, &pool, &query_code, 10);
            let got = scan(&segments, &pool, pool_len, &query_code, 10)
                .unwrap_or_else(|error| panic!("the scan must run: {error}"));
            assert_eq!(
                got, expected,
                "the single traversal must return the top 10 of a full sort"
            );
        }
    }

    #[test]
    fn a_pool_spanning_a_gap_between_segments_matches_a_full_sort() {
        let (a, b, _) = segments();
        let segments = build_with_gap(&a, &b);
        let query_code = [3_u64, 1, 2];

        // The first pool covers both sides of the gap, so its identifiers are
        // not contiguous; the second one is sparse on both sides of the same
        // gap. Both cross the boundary of the cursor.
        let bridging: RoaringBitmap = (0..100).chain(150..250).collect();
        let sparse: RoaringBitmap = (0..100)
            .filter(|iid| iid % 10 == 0)
            .chain((150..250).filter(|iid| iid % 10 == 0))
            .collect();

        for pool in [bridging, sparse] {
            let pool_len = u32::try_from(pool.len()).unwrap_or(u32::MAX);
            let full = brute_force(&segments, &pool, &query_code, 10);
            let got = scan(&segments, &pool, pool_len, &query_code, 10)
                .unwrap_or_else(|error| panic!("the scan must run: {error}"));
            assert_eq!(
                got, full,
                "the scan must match the full sort across the gap"
            );
        }
    }

    #[test]
    fn a_pool_identifier_outside_the_segments_is_refused() {
        let (a, b, _) = segments();
        let segments = build_with_gap(&a, &b);
        let query_code = [0_u64; 3];

        // `120` falls in the gap, `300` past the last segment: neither is
        // covered by a code, and the scan must refuse both rather than skip one
        // silently.
        for pool in [
            std::iter::once(120_u32).collect::<RoaringBitmap>(),
            std::iter::once(300_u32).collect::<RoaringBitmap>(),
        ] {
            let pool_len = u32::try_from(pool.len()).unwrap_or(u32::MAX);
            let error = scan(&segments, &pool, pool_len, &query_code, 10)
                .err()
                .unwrap_or_else(|| {
                    panic!("the scan must refuse an identifier outside the segments")
                });
            assert_eq!(
                error.code(),
                super::ErrorCode::Internal,
                "the scan must report a corrupted generation"
            );
        }
    }

    #[test]
    fn n_above_the_pool_returns_the_whole_pool() {
        let (a, b, c) = segments();
        let segments = build(&a, &b, &c);
        let query_code = [1_u64, 2, 3];
        let pool: RoaringBitmap = (0..300).filter(|iid| iid % 17 == 0).collect();
        let pool_len = u32::try_from(pool.len()).unwrap_or(u32::MAX);

        let none = scan(&segments, &pool, pool_len, &query_code, 0)
            .unwrap_or_else(|error| panic!("the scan must run: {error}"));
        assert!(
            none.is_empty(),
            "the scan must return no candidate when n is zero"
        );
        let got = scan(&segments, &pool, pool_len, &query_code, 1_000)
            .unwrap_or_else(|error| panic!("the scan must run: {error}"));
        assert_eq!(
            got.len(),
            usize::try_from(pool.len()).unwrap_or(usize::MAX),
            "the scan must return the whole pool when n exceeds it"
        );
        assert_eq!(
            got,
            brute_force(&segments, &pool, &query_code, 1_000),
            "the scan must match the full sort"
        );
    }

    #[test]
    fn the_segment_cursor_follows_unequal_segments() {
        let mut generator = Lcg(13);
        let words = 1_075 * super::words_per_code(DIMS);
        let codes: Vec<u64> = (0..words).map(|_| generator.next()).collect();
        let unequal = build_unequal(&codes);

        // A window that starts in the middle of the thousand-code segment: the
        // single binary search of the window lands there, not on the first one.
        let mut cursor = SegmentCursor::before(&unequal, 500);
        let segment = cursor
            .segment_of(500)
            .unwrap_or_else(|error| panic!("500 must be covered: {error}"));
        assert_eq!(
            segment.iid_start, 68,
            "the cursor must land inside segment 3"
        );
        assert_eq!(segment.count, 1_000);

        // Ascending identifiers: the cursor advances one segment at a time and
        // must not move back.
        for (iid, start) in [
            (501_u32, 68_u32),
            (1_067, 68),
            (1_068, 1_068),
            (1_074, 1_068),
        ] {
            let segment = cursor
                .segment_of(iid)
                .unwrap_or_else(|error| panic!("{iid} must be covered: {error}"));
            assert_eq!(
                segment.iid_start, start,
                "the cursor must hold the segment of {iid}"
            );
        }

        // Whole segments are skipped in one step: from the first identifier to
        // the last segment, and back to a fresh cursor at the very beginning.
        let mut cursor = SegmentCursor::before(&unequal, 0);
        let first = cursor
            .segment_of(0)
            .unwrap_or_else(|error| panic!("0 must be covered: {error}"));
        assert_eq!(first.iid_start, 0);
        assert_eq!(first.count, 1, "the first segment holds one code");
        let last = cursor
            .segment_of(1_074)
            .unwrap_or_else(|error| panic!("1_074 must be covered: {error}"));
        assert_eq!(last.iid_start, 1_068, "the cursor must cross the whole gap");

        // Segment edges: the last identifier of a segment belongs to it, and
        // the next one belongs to its successor.
        let mut cursor = SegmentCursor::before(&unequal, 0);
        for (iid, start) in [(0_u32, 0_u32), (1, 1), (4, 4), (68, 68), (1_068, 1_068)] {
            let segment = cursor
                .segment_of(iid)
                .unwrap_or_else(|error| panic!("{iid} must be covered: {error}"));
            assert_eq!(
                segment.iid_start, start,
                "identifier {iid} starts a segment"
            );
        }

        // An identifier in a gap, and one past the last segment, are refused.
        let (a, b, _) = segments();
        let gapped = build_with_gap(&a, &b);
        for iid in [120_u32, 300] {
            let mut cursor = SegmentCursor::before(&gapped, iid);
            let error = cursor
                .segment_of(iid)
                .err()
                .unwrap_or_else(|| panic!("{iid} must be refused"));
            assert_eq!(
                error.code(),
                super::ErrorCode::Internal,
                "an uncovered identifier is a corrupted generation"
            );
        }
    }

    #[test]
    fn a_window_of_the_scan_keeps_at_most_n_candidates() {
        let (a, b, c) = segments();
        let segments = build(&a, &b, &c);
        let scanner = Scan {
            segments: &segments,
            words: 3,
            query_code: &[0, 0, 0],
            n: 3,
            hamming: crate::kernels::hamming_function(),
        };
        let pool: RoaringBitmap = (0..300).collect();
        let got = scanner
            .window(&pool, 0, 299)
            .unwrap_or_else(|error| panic!("the window must scan: {error}"));
        assert_eq!(got.len(), 3, "a window keeps at most n candidates");
    }
}
