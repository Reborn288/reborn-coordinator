//! Whether the PAR2 recovery volumes published with an NZB can rebuild the
//! segments a replica check found missing or corrupt.
//!
//! Manual and indexer uploads have no job to publish again, so a round that
//! closes with missing segments must not throw away an NZB that a downloader
//! can still repair. The estimate is deliberately conservative: it only
//! answers "repairable" when the intact recovery blocks of every damaged
//! file's PAR2 set exceed an upper bound of the slices the losses touch.
//!
//! The map is built from the NZB alone (names and encoded segment sizes), so
//! the slice size of each set is estimated from its volumes: total encoded
//! bytes over the recovery blocks their names announce, minus a safety margin
//! for the packet headers and critical packets every volume also carries.

use reborn_nzb::{Nzb, published_file_name};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// PAR 2.0 caps a recovery set at 32 768 input slices.
const MAX_INPUT_SLICES: u64 = 32_768;
/// The estimated slice size is cut to this share, so the bound on damaged
/// slices stays high even though volumes also hold headers and copies of the
/// critical packets.
const SLICE_SAFETY_PERCENT: u64 = 80;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairMap {
    files: Vec<FileSpan>,
    /// Conservative slice size of each set, in encoded bytes.
    slices: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FileSpan {
    /// Absolute index of the file's first segment, in NZB order.
    first: u32,
    count: u32,
    /// Largest encoded segment of the file.
    seg: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    set: Option<u32>,
    /// Recovery blocks announced by a `.volX+Y.par2` name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blocks: Option<u32>,
    /// A `.par2` file that holds no recovery blocks (index or orphan set).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    par2: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepairVerdict {
    pub repairable: bool,
    /// Upper bound of the recovery blocks the losses need.
    pub needed: u64,
    /// Recovery blocks left intact in the damaged files' sets.
    pub available: u64,
}

/// `(base, blocks)` for `<base>.par2` (0 blocks) or `<base>.volX+Y.par2`.
fn par2_name(name: &str) -> Option<(&str, u32)> {
    let (stem, ext) = name.rsplit_once('.')?;
    if !ext.eq_ignore_ascii_case("par2") || stem.is_empty() {
        return None;
    }
    if let Some((base, vol)) = stem.rsplit_once('.')
        && let Some(rest) = vol.strip_prefix("vol").or_else(|| vol.strip_prefix("VOL"))
        && let Some((a, b)) = rest.split_once('+')
        && !base.is_empty()
        && !a.is_empty()
        && a.bytes().all(|c| c.is_ascii_digit())
        && let Ok(blocks) = b.parse::<u32>()
    {
        return Some((base, blocks));
    }
    Some((stem, 0))
}

impl RepairMap {
    pub fn from_nzb(nzb: &Nzb) -> Self {
        let names: Vec<&str> = nzb
            .files
            .iter()
            .map(|f| published_file_name(&f.subject))
            .collect();
        let mut bases: Vec<&str> = Vec::new();
        for name in &names {
            if let Some((base, _)) = par2_name(name)
                && !bases.contains(&base)
            {
                bases.push(base);
            }
        }
        let set_of = |name: &str| -> Option<u32> {
            let exact = bases.iter().position(|b| *b == name);
            let stem = name.rsplit_once('.').map(|(s, _)| s);
            exact
                .or_else(|| stem.and_then(|s| bases.iter().position(|b| *b == s)))
                .map(|i| i as u32)
        };
        let mut files = Vec::with_capacity(nzb.files.len());
        let mut first = 0u32;
        for (file, name) in nzb.files.iter().zip(&names) {
            let count = file.segments.len() as u32;
            let seg = file.segments.iter().map(|s| s.bytes).max().unwrap_or(0);
            let span = match par2_name(name) {
                Some((base, blocks)) => FileSpan {
                    first,
                    count,
                    seg,
                    set: bases.iter().position(|b| *b == base).map(|i| i as u32),
                    blocks: (blocks > 0).then_some(blocks),
                    par2: blocks == 0,
                },
                None => FileSpan {
                    first,
                    count,
                    seg,
                    set: set_of(name),
                    blocks: None,
                    par2: false,
                },
            };
            files.push(span);
            first = first.saturating_add(count);
        }
        let slices = (0..bases.len() as u32)
            .map(|set| {
                let in_set = files.iter().filter(|f| f.set == Some(set));
                let (vol_bytes, blocks) = in_set
                    .clone()
                    .filter_map(|f| f.blocks.map(|b| (f.bytes(nzb), u64::from(b))))
                    .fold((0u64, 0u64), |(a, b), (x, y)| (a + x, b + y));
                let data: u64 = in_set
                    .filter(|f| f.blocks.is_none() && !f.par2)
                    .map(|f| f.bytes(nzb))
                    .sum();
                if blocks == 0 {
                    return 0;
                }
                let estimate = vol_bytes / blocks * SLICE_SAFETY_PERCENT / 100;
                estimate.max(data.div_ceil(MAX_INPUT_SLICES)).max(1)
            })
            .collect();
        Self { files, slices }
    }

    /// Whether every missing or corrupt segment (absolute indices) can be
    /// rebuilt from the intact recovery blocks.
    pub fn verdict(&self, bad: &BTreeSet<u32>) -> RepairVerdict {
        let mut needed = vec![0u64; self.slices.len()];
        let mut lost = vec![0u64; self.slices.len()];
        let mut blocks = vec![0u64; self.slices.len()];
        let mut unprotected = false;
        let mut covered = 0usize;
        for f in &self.files {
            let end = f.first.saturating_add(f.count);
            let runs = runs(bad.range(f.first..end));
            covered += runs.iter().map(|r| r.len()).sum::<usize>();
            let set = f.set.map(|s| s as usize);
            if let (Some(s), Some(b)) = (set, f.blocks) {
                blocks[s] += u64::from(b);
            }
            if runs.is_empty() || f.par2 {
                continue;
            }
            let Some(s) = set.filter(|&s| self.slices[s] > 0) else {
                unprotected |= f.blocks.is_none();
                continue;
            };
            let touched: u64 = runs
                .iter()
                .map(|r| (r.len() as u64 * f.seg).div_ceil(self.slices[s]) + 1)
                .sum();
            match f.blocks {
                Some(b) => lost[s] += touched.min(u64::from(b)),
                None => needed[s] += touched,
            }
        }
        let damaged = needed.iter().enumerate().filter(|(_, n)| **n > 0);
        let available: u64 = damaged
            .clone()
            .map(|(s, _)| blocks[s].saturating_sub(lost[s]))
            .sum();
        let repairable = !unprotected
            && covered == bad.len()
            && damaged
                .clone()
                .all(|(s, n)| *n <= blocks[s].saturating_sub(lost[s]));
        RepairVerdict {
            repairable,
            needed: needed.iter().sum(),
            available,
        }
    }
}

impl FileSpan {
    fn bytes(&self, nzb: &Nzb) -> u64 {
        let first = self.first as usize;
        let mut at = 0usize;
        for file in &nzb.files {
            if at == first {
                return file.segments.iter().map(|s| s.bytes).sum();
            }
            at += file.segments.len();
        }
        0
    }
}

/// Splits sorted indices into runs of consecutive ones.
fn runs<'a>(indices: impl Iterator<Item = &'a u32>) -> Vec<std::ops::Range<u32>> {
    let mut out: Vec<std::ops::Range<u32>> = Vec::new();
    for &i in indices {
        match out.last_mut() {
            Some(r) if r.end == i => r.end = i + 1,
            _ => out.push(i..i + 1),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use reborn_nzb::{NzbFile, Segment};

    const SEG: u64 = 768_000;

    fn file(name: &str, segments: u32, last: u64) -> NzbFile {
        NzbFile {
            poster: "p <p@p>".into(),
            date: 0,
            subject: format!("\"{name}\" yEnc (1/{segments})"),
            groups: vec!["alt.binaries.test".into()],
            segments: (1..=segments)
                .map(|n| Segment {
                    number: n,
                    bytes: if n == segments { last } else { SEG },
                    message_id: format!("{name}-{n}@test"),
                })
                .collect(),
        }
    }

    /// A 1 000-segment MKV with 5 % PAR2 in exponential volumes whose slices
    /// are one segment each, as Reborn's own encoder publishes them.
    fn movie() -> Nzb {
        let volume = |name: &str, blocks: u32| {
            // Each recovery packet is one slice plus a 68-byte header, and
            // every volume repeats the critical packets a few times.
            let bytes = u64::from(blocks) * (SEG + 68) + 40_000;
            file(name, bytes.div_ceil(SEG) as u32, bytes % SEG + 1)
        };
        Nzb {
            meta: vec![],
            files: vec![
                file("movie.mkv", 1000, 1000),
                file("movie.par2", 1, 40_000),
                volume("movie.vol00+01.par2", 1),
                volume("movie.vol01+02.par2", 2),
                volume("movie.vol03+04.par2", 4),
                volume("movie.vol07+08.par2", 8),
                volume("movie.vol15+16.par2", 16),
                volume("movie.vol31+19.par2", 19),
            ],
        }
    }

    fn set(indices: impl IntoIterator<Item = u32>) -> BTreeSet<u32> {
        indices.into_iter().collect()
    }

    #[test]
    fn scattered_losses_within_the_recovery_blocks_are_repairable() {
        let map = RepairMap::from_nzb(&movie());
        let v = map.verdict(&set([3, 200, 201, 202, 640, 999]));
        assert!(v.repairable, "{v:?}");
        assert_eq!(v.available, 50);
        assert!(v.needed <= v.available);
    }

    #[test]
    fn losses_beyond_the_recovery_blocks_are_not_repairable() {
        let map = RepairMap::from_nzb(&movie());
        let v = map.verdict(&set((0..60).map(|i| i * 10)));
        assert!(!v.repairable, "{v:?}");
    }

    #[test]
    fn a_damaged_volume_only_counts_its_lost_blocks() {
        let nzb = movie();
        let map = RepairMap::from_nzb(&nzb);
        // First segment of the 19-block volume, right after the 16-block one.
        let vol19 = nzb.files[..7]
            .iter()
            .map(|f| f.segments.len() as u32)
            .sum::<u32>();
        let v = map.verdict(&set([5, 6, vol19]));
        assert!(v.repairable, "{v:?}");
        assert!(v.available < 50 && v.available >= 47, "{v:?}");
        // Losing every volume leaves nothing to repair with.
        let all_vols = set(1001..nzb.files.iter().map(|f| f.segments.len() as u32).sum());
        let mut bad = all_vols;
        bad.insert(5);
        assert!(!map.verdict(&bad).repairable);
    }

    #[test]
    fn losing_only_par2_files_keeps_the_data_intact() {
        let map = RepairMap::from_nzb(&movie());
        assert!(map.verdict(&set([1000, 1001])).repairable);
    }

    #[test]
    fn files_without_recovery_blocks_are_never_repairable() {
        let nzb = Nzb {
            meta: vec![],
            files: vec![file("movie.mkv", 100, 10), file("movie.nfo", 1, 900)],
        };
        let map = RepairMap::from_nzb(&nzb);
        assert!(!map.verdict(&set([4])).repairable);
        // An index with no volumes cannot repair anything either.
        let mut with_index = nzb.clone();
        with_index.files.push(file("movie.par2", 1, 40_000));
        assert!(
            !RepairMap::from_nzb(&with_index)
                .verdict(&set([4]))
                .repairable
        );
    }

    #[test]
    fn per_file_sets_only_repair_their_own_file() {
        let nzb = Nzb {
            meta: vec![],
            files: vec![
                file("abc-1.mkv", 100, 10),
                file("abc-1.mkv.vol0+10.par2", 11, 10),
                file("abc-2.mkv", 100, 10),
            ],
        };
        let map = RepairMap::from_nzb(&nzb);
        assert!(map.verdict(&set([3])).repairable);
        assert!(!map.verdict(&set([112])).repairable);
    }

    #[test]
    fn unknown_indices_are_not_repairable() {
        let map = RepairMap::from_nzb(&movie());
        assert!(!map.verdict(&set([u32::MAX])).repairable);
    }

    #[test]
    fn the_map_round_trips_through_json() {
        let map = RepairMap::from_nzb(&movie());
        let json = serde_json::to_string(&map).unwrap();
        assert_eq!(serde_json::from_str::<RepairMap>(&json).unwrap(), map);
    }
}
