//! Moving averages (roadmap 10a): simple, exponential and weighted, of a bar's close, its
//! midpoint (HL2) or its typical price (HLC3), over the chart's own bars (any timeframe, tick,
//! volume, range and seconds bars included). No engine node: like Volume, a moving average is
//! a function of the bars the chart shows, so it always agrees with its candles.
//!
//! Exactness: a bar's source is scaled by 6 (`6·C`, `3·(H+L)`, `2·(H+L+C)`) so every source
//! is an integer; the simple and weighted sums are exact `i128` and divided once, at the end.
//! The exponential average is recursive (`f64`), seeded with the simple average of its first
//! `length` bars, so it depends on how much history is loaded (it converges within a few
//! lengths; `docs/known-gaps.md`). Every value is a display value (`f64`), never an order
//! price.
//!
//! [`scan`] walks the bars without allocating (`tests/no_alloc.rs`): the simple and weighted
//! averages from `length − 1` bars before the first one asked for, the exponential from the
//! first bar.

use serde::{Deserialize, Serialize};

use lines_core::Bar;

/// Which average.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaKind {
    /// Exponential: `α = 2 / (length + 1)`.
    #[default]
    Ema,
    /// Simple: the mean of the last `length` sources.
    Sma,
    /// Weighted: the newest source weighs `length`, the oldest 1.
    Wma,
}

impl MaKind {
    pub const ALL: [MaKind; 3] = [MaKind::Ema, MaKind::Sma, MaKind::Wma];

    pub fn label(self) -> &'static str {
        match self {
            MaKind::Ema => "EMA",
            MaKind::Sma => "SMA",
            MaKind::Wma => "WMA",
        }
    }
}

/// What each bar contributes.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaSource {
    #[default]
    Close,
    /// `(high + low) / 2`.
    Hl2,
    /// The typical price, `(high + low + close) / 3`.
    Hlc3,
}

impl MaSource {
    pub const ALL: [MaSource; 3] = [MaSource::Close, MaSource::Hl2, MaSource::Hlc3];

    pub fn label(self) -> &'static str {
        match self {
            MaSource::Close => "Close",
            MaSource::Hl2 => "HL2",
            MaSource::Hlc3 => "HLC3",
        }
    }

    /// The bar's source times 6 (exact for every source).
    pub fn scaled(self, b: &Bar) -> i128 {
        let (h, l, c) = (
            i128::from(b.high.0),
            i128::from(b.low.0),
            i128::from(b.close.0),
        );
        match self {
            MaSource::Close => 6 * c,
            MaSource::Hl2 => 3 * (h + l),
            MaSource::Hlc3 => 2 * (h + l + c),
        }
    }
}

/// A moving average's options. Every field is optional in files (EMA 20 of the close).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct MaSpec {
    /// Which average (`"ma"`: the config's own `"kind"` is the study's).
    #[serde(rename = "ma")]
    pub kind: MaKind,
    /// Bars averaged, `1..=MAX_LEN` (kept in range on reading: [`MaSpec::period`]).
    pub length: u16,
    #[serde(skip_serializing_if = "MaSource::is_close")]
    pub source: MaSource,
}

impl MaSource {
    fn is_close(&self) -> bool {
        *self == MaSource::Close
    }
}

impl Default for MaSpec {
    fn default() -> Self {
        MaSpec {
            kind: MaKind::Ema,
            length: 20,
            source: MaSource::Close,
        }
    }
}

impl MaSpec {
    /// The longest average (a damaged file never asks for a huge window).
    pub const MAX_LEN: u16 = 500;
    /// The lengths the Studies menu offers first.
    pub const PRESETS: [u16; 6] = [5, 9, 20, 50, 100, 200];

    /// The length, in range.
    pub fn period(&self) -> usize {
        usize::from(self.length.clamp(1, Self::MAX_LEN))
    }

    /// Its name as the legend and tags write it: "EMA 20", "SMA 50 HL2".
    pub fn write_name<W: std::fmt::Write>(&self, out: &mut W) -> std::fmt::Result {
        write!(out, "{} {}", self.kind.label(), self.period())?;
        if self.source != MaSource::Close {
            write!(out, " {}", self.source.label())?;
        }
        Ok(())
    }

    pub fn name(&self) -> String {
        let mut s = String::new();
        let _ = self.write_name(&mut s);
        s
    }
}

/// Call `f(i, value)` for every bar `i` in `from..to` (clamped to the bars) that has a value:
/// from the `length`th bar on (the first `length − 1` bars have none). Allocation-free.
pub fn scan(spec: &MaSpec, bars: &[Bar], from: usize, to: usize, mut f: impl FnMut(usize, f64)) {
    let to = to.min(bars.len());
    let n = spec.period();
    if from >= to || to < n {
        return;
    }
    let src = |i: usize| spec.source.scaled(&bars[i]);
    match spec.kind {
        MaKind::Sma => {
            // Exact running sum over the window ending at `i`.
            let start = from.max(n - 1);
            let mut sum: i128 = (start + 1 - n..=start).map(src).sum();
            let div = 6.0 * n as f64;
            for i in start..to {
                if i > start {
                    sum += src(i) - src(i - n);
                }
                f(i, sum as f64 / div);
            }
        }
        MaKind::Wma => {
            // num = Σ weight·source (newest weighs n), sum = Σ source, both exact.
            let start = from.max(n - 1);
            let first = start + 1 - n;
            let mut sum: i128 = 0;
            let mut num: i128 = 0;
            for (w, j) in (first..=start).enumerate() {
                let v = src(j);
                sum += v;
                num += (w as i128 + 1) * v;
            }
            let div = 6.0 * (n * (n + 1) / 2) as f64;
            for i in start..to {
                if i > start {
                    let v = src(i);
                    num += n as i128 * v - sum;
                    sum += v - src(i - n);
                }
                f(i, num as f64 / div);
            }
        }
        MaKind::Ema => {
            let alpha = 2.0 / (n as f64 + 1.0);
            let seed: i128 = (0..n).map(src).sum();
            let mut ema = seed as f64 / (6.0 * n as f64);
            for i in n - 1..to {
                if i >= n {
                    let v = src(i) as f64 / 6.0;
                    ema += alpha * (v - ema);
                }
                if i >= from {
                    f(i, ema);
                }
            }
        }
    }
}

/// The value at the newest bar (`None`: fewer bars than the length).
pub fn newest(spec: &MaSpec, bars: &[Bar]) -> Option<f64> {
    let mut out = None;
    let last = bars.len().checked_sub(1)?;
    scan(spec, bars, last, bars.len(), |_, v| out = Some(v));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use lines_core::{Price, Qty, UtcMillis};

    fn bar(i: i64, h: i64, l: i64, c: i64) -> Bar {
        Bar {
            time: UtcMillis(i * 60_000),
            open: Price(c),
            high: Price(h),
            low: Price(l),
            close: Price(c),
            volume: Qty(1),
        }
    }

    fn closes(cs: &[i64]) -> Vec<Bar> {
        cs.iter()
            .enumerate()
            .map(|(i, &c)| bar(i as i64, c + 2, c - 2, c))
            .collect()
    }

    fn all(spec: &MaSpec, bars: &[Bar]) -> Vec<Option<f64>> {
        let mut out = vec![None; bars.len()];
        scan(spec, bars, 0, bars.len(), |i, v| out[i] = Some(v));
        out
    }

    fn spec(kind: MaKind, length: u16) -> MaSpec {
        MaSpec {
            kind,
            length,
            source: MaSource::Close,
        }
    }

    #[test]
    fn sma_is_the_mean_of_the_last_n() {
        let b = closes(&[10, 20, 30, 40, 50]);
        let v = all(&spec(MaKind::Sma, 3), &b);
        assert_eq!(v, vec![None, None, Some(20.0), Some(30.0), Some(40.0)]);
        // Starting mid-way gives the same values (the window is summed from its start).
        let mut tail = Vec::new();
        scan(&spec(MaKind::Sma, 3), &b, 3, 5, |i, v| tail.push((i, v)));
        assert_eq!(tail, vec![(3, 30.0), (4, 40.0)]);
    }

    #[test]
    fn wma_weighs_the_newest_most() {
        let b = closes(&[10, 20, 30, 40]);
        let v = all(&spec(MaKind::Wma, 3), &b);
        // (1·10 + 2·20 + 3·30) / 6 = 23.33…, then (1·20 + 2·30 + 3·40) / 6 = 33.33…
        assert!((v[2].unwrap() - 140.0 / 6.0).abs() < 1e-9);
        assert!((v[3].unwrap() - 200.0 / 6.0).abs() < 1e-9);
        let mut tail = Vec::new();
        scan(&spec(MaKind::Wma, 3), &b, 3, 4, |_, v| tail.push(v));
        assert_eq!(tail[0], v[3].unwrap(), "exact from any start");
    }

    #[test]
    fn ema_seeds_with_the_sma_then_recurses() {
        let b = closes(&[10, 20, 30, 40]);
        let v = all(&spec(MaKind::Ema, 3), &b);
        assert_eq!(v[..2], [None, None]);
        assert_eq!(v[2], Some(20.0));
        // α = 0.5: 20 + 0.5 · (40 − 20) = 30.
        assert_eq!(v[3], Some(30.0));
        assert_eq!(newest(&spec(MaKind::Ema, 3), &b), Some(30.0));
    }

    #[test]
    fn sources_are_exact() {
        let b = vec![bar(0, 101, 100, 100)];
        let one = |source| {
            let s = MaSpec {
                kind: MaKind::Sma,
                length: 1,
                source,
            };
            newest(&s, &b).unwrap()
        };
        assert_eq!(one(MaSource::Close), 100.0);
        assert_eq!(one(MaSource::Hl2), 100.5);
        assert!((one(MaSource::Hlc3) - 301.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn too_few_bars_have_no_value_and_lengths_stay_in_range() {
        let b = closes(&[10, 20]);
        assert_eq!(newest(&spec(MaKind::Sma, 3), &b), None);
        assert_eq!(spec(MaKind::Ema, 0).period(), 1);
        assert_eq!(spec(MaKind::Ema, 9_999).period(), 500);
        assert_eq!(newest(&spec(MaKind::Ema, 0), &b), Some(20.0));
    }

    #[test]
    fn names_and_files() {
        assert_eq!(spec(MaKind::Ema, 20).name(), "EMA 20");
        let hl2 = MaSpec {
            source: MaSource::Hl2,
            ..spec(MaKind::Sma, 50)
        };
        assert_eq!(hl2.name(), "SMA 50 HL2");
        let json = serde_json::to_string(&hl2).unwrap();
        assert_eq!(json, r#"{"ma":"sma","length":50,"source":"hl2"}"#);
        assert_eq!(serde_json::from_str::<MaSpec>(&json).unwrap(), hl2);
        assert_eq!(
            serde_json::from_str::<MaSpec>("{}").unwrap(),
            MaSpec::default()
        );
    }
}
