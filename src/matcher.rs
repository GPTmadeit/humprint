//! Slides the recording's ENF trace along the reference and scores every one-second offset
//! by Pearson correlation (FFT-based, so a year of reference takes seconds). Then checks the
//! recording piece by piece against the best alignment to find cuts and inserts.

use rustfft::{FftPlanner, num_complex::Complex};

#[derive(Clone, Debug)]
pub struct Candidate {
    pub offset: usize,
    pub corr: f64,
    /// RMS difference after removing a constant offset (audio clocks run slightly fast or slow), Hz.
    pub rmse: f64,
    /// Mean of reference minus recording at this alignment, Hz.
    pub bias: f64,
}

pub struct MatchResult {
    pub candidates: Vec<Candidate>,
    /// Number of offsets scored.
    pub scanned: usize,
    pub mean: f64,
    pub std: f64,
}

/// Smooths the reference with the same Hann window the extractor uses, so both sides measure
/// the same thing: an average frequency over the window, not an instantaneous reading.
pub fn smooth_like_extractor(r: &[f64], window_s: usize) -> Vec<f64> {
    let n = window_s.max(1) + 1;
    let half = (n / 2) as i64;
    let w: Vec<f64> = (0..n).map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * (i as f64 + 0.5) / n as f64).cos()).collect();
    (0..r.len() as i64)
        .map(|i| {
            if !r[i as usize].is_finite() {
                return f64::NAN;
            }
            let (mut s, mut ws) = (0.0, 0.0);
            for (k, wk) in w.iter().enumerate() {
                let j = i + k as i64 - half;
                if j >= 0 && (j as usize) < r.len() && r[j as usize].is_finite() {
                    s += wk * r[j as usize];
                    ws += wk;
                }
            }
            s / ws
        })
        .collect()
}

/// Fills short reference gaps by linear interpolation; returns the filled series and a
/// mask of where real data was.
fn fill(r: &[f64]) -> (Vec<f64>, Vec<bool>) {
    let mask: Vec<bool> = r.iter().map(|v| v.is_finite()).collect();
    let mut out = r.to_vec();
    let mut last: Option<usize> = None;
    for i in 0..out.len() {
        if mask[i] {
            if let Some(l) = last
                && i - l > 1
            {
                for j in l + 1..i {
                    out[j] = out[l] + (out[i] - out[l]) * (j - l) as f64 / (i - l) as f64;
                }
            }
            last = Some(i);
        }
    }
    for v in out.iter_mut() {
        if !v.is_finite() {
            *v = 0.0;
        }
    }
    (out, mask)
}

/// `c[o] = Σ_i a[i] · b[o + i]` for every o with the window fully inside b, via overlap-save.
fn correlate_many(a: &[&[f64]], b: &[&[f64]], pairs: &[(usize, usize)], n: usize) -> Vec<Vec<f64>> {
    let m = b[0].len();
    if m < n {
        return vec![vec![]; pairs.len()];
    }
    let outs = m - n + 1;
    let l = (4 * n).next_power_of_two().max(1 << 18);
    let mut planner = FftPlanner::<f64>::new();
    let fwd = planner.plan_fft_forward(l);
    let inv = planner.plan_fft_inverse(l);
    let spec = |x: &[f64]| {
        let mut v: Vec<Complex<f64>> = x.iter().map(|&r| Complex::new(r, 0.0)).collect();
        v.resize(l, Complex::new(0.0, 0.0));
        fwd.process(&mut v);
        v
    };
    let a_spec: Vec<Vec<Complex<f64>>> = a.iter().map(|x| spec(x)).collect();
    let mut result = vec![vec![0.0; outs]; pairs.len()];
    let step = l - n + 1;
    let mut s = 0;
    while s < outs {
        let end = (s + l).min(m);
        let b_spec: Vec<Vec<Complex<f64>>> = b.iter().map(|x| spec(&x[s..end])).collect();
        for (pi, &(ai, bi)) in pairs.iter().enumerate() {
            let mut prod: Vec<Complex<f64>> = a_spec[ai].iter().zip(&b_spec[bi]).map(|(x, y)| x.conj() * y).collect();
            inv.process(&mut prod);
            let take = step.min(outs - s);
            for k in 0..take {
                result[pi][s + k] = prod[k].re / l as f64;
            }
        }
        s += step;
    }
    result
}

/// Scores every alignment of `trace` (NaN = no hum) within `reference` (NaN = missing data).
/// Offsets where more than 10% of the reference is missing are skipped.
pub fn scan(trace: &[f64], reference: &[f64], top: usize) -> MatchResult {
    let n = trace.len();
    let valid: Vec<bool> = trace.iter().map(|v| v.is_finite()).collect();
    let nv = valid.iter().filter(|v| **v).count() as f64;
    if n == 0 || reference.len() < n || nv < 10.0 {
        return MatchResult { candidates: vec![], scanned: 0, mean: 0.0, std: 0.0 };
    }
    let xmean = trace.iter().filter(|v| v.is_finite()).sum::<f64>() / nv;
    let x: Vec<f64> = trace.iter().map(|v| if v.is_finite() { v - xmean } else { 0.0 }).collect();
    let m: Vec<f64> = valid.iter().map(|&b| if b { 1.0 } else { 0.0 }).collect();
    let sxx: f64 = x.iter().map(|v| v * v).sum();

    let (rf, rmask) = fill(reference);
    let rmean = {
        let (s, c) = rf.iter().zip(&rmask).filter(|(_, k)| **k).fold((0.0, 0.0), |(s, c), (v, _)| (s + v, c + 1.0));
        if c > 0.0 { s / c } else { 0.0 }
    };
    let r: Vec<f64> = rf.iter().zip(&rmask).map(|(v, k)| if *k || *v != 0.0 { v - rmean } else { 0.0 }).collect();
    let r2: Vec<f64> = r.iter().map(|v| v * v).collect();
    let c = correlate_many(&[&x, &m], &[&r, &r2], &[(0, 0), (1, 0), (1, 1)], n);
    let (sxr, sr, srr) = (&c[0], &c[1], &c[2]);

    // Rolling count of real reference data in each window.
    let mut prefix = vec![0u32; rmask.len() + 1];
    for (i, &k) in rmask.iter().enumerate() {
        prefix[i + 1] = prefix[i] + k as u32;
    }
    let outs = sxr.len();
    let mut corr = vec![f64::NAN; outs];
    for o in 0..outs {
        let have = prefix[o + n] - prefix[o];
        if (have as f64) < 0.9 * n as f64 {
            continue;
        }
        let var_r = srr[o] - sr[o] * sr[o] / nv;
        if var_r <= 1e-12 || sxx <= 1e-12 {
            continue;
        }
        corr[o] = sxr[o] / (sxx * var_r).sqrt();
    }
    let finite: Vec<f64> = corr.iter().cloned().filter(|v| v.is_finite()).collect();
    let mean = finite.iter().sum::<f64>() / finite.len().max(1) as f64;
    let std = (finite.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / finite.len().max(1) as f64).sqrt();

    // Shortlist the 300 best correlation peaks (30 s apart), then rank them by residual error:
    // correlation is blunt on a slowly wandering signal, the residual is sharp.
    let mut order: Vec<usize> = (0..outs).filter(|&o| corr[o].is_finite()).collect();
    order.sort_by(|&a, &b| corr[b].total_cmp(&corr[a]));
    let mut short: Vec<usize> = vec![];
    for o in order {
        if short.iter().all(|&p| p.abs_diff(o) >= 30) {
            short.push(o);
            if short.len() >= 300 {
                break;
            }
        }
    }
    let mut scored: Vec<Candidate> = short
        .into_iter()
        .map(|o| {
            // Refine to the best residual within ±3 s of the correlation peak.
            let (o, (rm, bias)) = (o.saturating_sub(3)..=(o + 3).min(outs - 1)).map(|k| (k, rmse_at(trace, reference, k))).min_by(|a, b| a.1.0.total_cmp(&b.1.0)).unwrap();
            Candidate { offset: o, corr: corr[o], rmse: rm, bias }
        })
        .filter(|c| c.rmse.is_finite())
        .collect();
    scored.sort_by(|a, b| a.rmse.total_cmp(&b.rmse));
    let sep = (n / 2).max(60);
    let mut candidates: Vec<Candidate> = vec![];
    for c in scored {
        if candidates.iter().all(|p| p.offset.abs_diff(c.offset) >= sep) {
            candidates.push(c);
            if candidates.len() >= top {
                break;
            }
        }
    }
    MatchResult { candidates, scanned: finite.len(), mean, std }
}

/// RMS error and mean bias between trace and reference at offset `o`, after removing the bias.
pub fn rmse_at(trace: &[f64], reference: &[f64], o: usize) -> (f64, f64) {
    let pairs: Vec<(f64, f64)> = trace.iter().enumerate().filter_map(|(i, &x)| reference.get(o + i).map(|&r| (x, r))).filter(|(x, r)| x.is_finite() && r.is_finite()).collect();
    if pairs.is_empty() {
        return (f64::NAN, f64::NAN);
    }
    let bias = pairs.iter().map(|(x, r)| r - x).sum::<f64>() / pairs.len() as f64;
    ((pairs.iter().map(|(x, r)| (r - x - bias).powi(2)).sum::<f64>() / pairs.len() as f64).sqrt(), bias)
}

fn pearson(a: &[f64], b: &[f64]) -> Option<(f64, f64, usize)> {
    let p: Vec<(f64, f64)> = a.iter().zip(b).filter(|(x, y)| x.is_finite() && y.is_finite()).map(|(x, y)| (*x, *y)).collect();
    if p.len() < 10 {
        return None;
    }
    let n = p.len() as f64;
    let (ma, mb) = (p.iter().map(|q| q.0).sum::<f64>() / n, p.iter().map(|q| q.1).sum::<f64>() / n);
    let (mut sab, mut saa, mut sbb) = (0.0, 0.0, 0.0);
    for (x, y) in &p {
        sab += (x - ma) * (y - mb);
        saa += (x - ma).powi(2);
        sbb += (y - mb).powi(2);
    }
    let rmse = (p.iter().map(|(x, y)| ((y - mb) - (x - ma)).powi(2)).sum::<f64>() / n).sqrt();
    if saa <= 1e-14 || sbb <= 1e-14 {
        return Some((0.0, rmse, p.len()));
    }
    Some((sab / (saa * sbb).sqrt(), rmse, p.len()))
}

#[derive(Clone, Debug, PartialEq)]
pub enum SegmentState {
    /// Lines up with the main alignment.
    Aligned,
    /// Lines up much better at a different offset: material was cut (positive) or added (negative).
    Shifted(i64),
    /// Doesn't line up anywhere nearby.
    Mismatch,
    /// Too little hum, or the grid was too steady here to tell.
    Unclear,
}

#[derive(Clone, Debug)]
pub struct Segment {
    pub start: usize,
    pub len: usize,
    pub state: SegmentState,
    pub corr: f64,
    pub rmse: f64,
}

/// Checks the recording in overlapping pieces against the reference around `offset`.
pub fn segments(trace: &[f64], reference: &[f64], offset: usize, seg: usize, search: usize) -> Vec<Segment> {
    let mut out = vec![];
    let hop = (seg / 2).max(10);
    let mut s = 0;
    while s + seg <= trace.len() {
        let piece = &trace[s..s + seg];
        let at = |o: i64| -> Option<(f64, f64, usize)> {
            let start = offset as i64 + s as i64 + o;
            if start < 0 || start as usize + seg > reference.len() {
                return None;
            }
            pearson(piece, &reference[start as usize..start as usize + seg])
        };
        let ref_std = {
            let st = offset + s;
            let w: Vec<f64> = reference.get(st..st + seg).unwrap_or(&[]).iter().cloned().filter(|v| v.is_finite()).collect();
            let m = w.iter().sum::<f64>() / w.len().max(1) as f64;
            (w.iter().map(|v| (v - m).powi(2)).sum::<f64>() / w.len().max(1) as f64).sqrt()
        };
        let (mut corr, mut rmse) = (f64::NAN, f64::NAN);
        let state = match at(0) {
            None => SegmentState::Unclear,
            Some((_, _, cnt)) if cnt < seg / 2 => SegmentState::Unclear,
            Some((c0, e0, _)) => {
                corr = c0;
                rmse = e0;
                // Best local alignment by residual error, which separates offsets far better than
                // correlation does on a slowly wandering signal.
                let mut best = (0i64, c0, e0);
                for o in -(search as i64)..=(search as i64) {
                    if let Some((c2, e2, n2)) = at(o)
                        && n2 >= seg / 2
                        && e2 < best.2
                    {
                        best = (o, c2, e2);
                    }
                }
                let fits_here = e0 < 0.004 || c0 >= 0.7;
                let much_better_elsewhere = best.0.abs() > 2 && e0 > 1.6 * best.2 + 0.0008 && best.1 >= 0.8;
                if ref_std < 0.002 {
                    // The grid barely moved: nothing to line up against.
                    if e0 < 0.004 { SegmentState::Aligned } else { SegmentState::Unclear }
                } else if much_better_elsewhere {
                    SegmentState::Shifted(best.0)
                } else if fits_here {
                    SegmentState::Aligned
                } else {
                    SegmentState::Mismatch
                }
            }
        };
        out.push(Segment { start: s, len: seg, state, corr, rmse });
        s += hop;
    }
    out
}

/// A stretch of the recording that follows the grid continuously.
#[derive(Clone, Debug)]
pub struct Piece {
    /// Seconds into the trace (not the recording; add the trace lead for that).
    pub from: usize,
    pub to: usize,
    /// Reference index that trace index 0 would have if this piece were placed correctly.
    pub align: i64,
    pub rmse: f64,
    /// How many times worse the best alignment elsewhere in the whole reference fits this piece.
    pub uniqueness: f64,
}

fn sq_err(trace: &[f64], reference: &[f64], align: i64, i: usize, bias: f64) -> f64 {
    let j = align + i as i64;
    if j < 0 {
        return 0.0;
    }
    match (trace.get(i), reference.get(j as usize)) {
        (Some(x), Some(r)) if x.is_finite() && r.is_finite() => (r - x - bias).powi(2),
        _ => 0.0,
    }
}

/// Splits the recording into continuous pieces from the segment check, places each cut to the
/// second, and checks each piece's placement against the whole reference independently.
pub fn reconstruct(trace: &[f64], reference: &[f64], offset: usize, segs: &[Segment]) -> Vec<Piece> {
    // Runs of segments that agree on a shift; unclear segments don't break a run.
    let mut groups: Vec<(i64, usize, usize)> = vec![]; // (shift, from, to)
    for sg in segs {
        let shift = match sg.state {
            SegmentState::Aligned => 0,
            SegmentState::Shifted(d) => d,
            _ => continue,
        };
        match groups.last_mut() {
            Some(g) if g.0 == shift => g.2 = sg.start + sg.len,
            _ => groups.push((shift, sg.start, sg.start + sg.len)),
        }
    }
    if groups.is_empty() {
        groups.push((0, 0, trace.len()));
    }
    // Cut points between neighbouring groups: minimise total error with A before and B after.
    let mut cuts = vec![0usize];
    for w in groups.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        let (ala, alb) = (offset as i64 + a.0, offset as i64 + b.0);
        let lo = a.1.min(b.1);
        let hi = b.2.max(a.2).min(trace.len());
        let bias_a = rmse_at(&trace[a.1..a.2.min(trace.len())], reference, (ala + a.1 as i64).max(0) as usize).1;
        let bias_b = rmse_at(&trace[b.1..b.2.min(trace.len())], reference, (alb + b.1 as i64).max(0) as usize).1;
        let (bias_a, bias_b) = (if bias_a.is_finite() { bias_a } else { 0.0 }, if bias_b.is_finite() { bias_b } else { 0.0 });
        let mut best = (f64::INFINITY, lo);
        let total_b: f64 = (lo..hi).map(|i| sq_err(trace, reference, alb, i, bias_b)).sum();
        let mut acc_a = 0.0;
        let mut acc_b = total_b;
        for t in lo..=hi {
            let c = acc_a + acc_b;
            if c < best.0 {
                best = (c, t);
            }
            if t < hi {
                acc_a += sq_err(trace, reference, ala, t, bias_a);
                acc_b -= sq_err(trace, reference, alb, t, bias_b);
            }
        }
        cuts.push(best.1.max(*cuts.last().unwrap()));
    }
    cuts.push(trace.len());
    groups
        .iter()
        .enumerate()
        .map(|(k, g)| {
            let (from, to) = (cuts[k], cuts[k + 1]);
            let align = offset as i64 + g.0;
            let piece = &trace[from..to];
            let at = (align + from as i64).max(0) as usize;
            let rmse = rmse_at(piece, reference, at).0;
            // Independent check: where in the whole reference does this piece fit best?
            let uniqueness = if piece.iter().filter(|v| v.is_finite()).count() >= 60 {
                let r = scan(piece, reference, 2);
                match (r.candidates.first(), r.candidates.get(1)) {
                    (Some(b), Some(n)) if b.offset.abs_diff(at) <= 3 => n.rmse / b.rmse.max(1e-5),
                    (Some(_), _) => 0.0, // fits better somewhere else entirely
                    _ => f64::NAN,
                }
            } else {
                f64::NAN
            };
            Piece { from, to, align, rmse, uniqueness }
        })
        .collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Six hours of real GB grid frequency (NESO), 2026-10-14 12:00–18:00 UTC.
    pub fn real_grid() -> Vec<f64> {
        include_bytes!("../tests/data/gb-2026-10-14T12.bin").chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).map(|v| if v == i16::MIN { f64::NAN } else { 50.0 + v as f64 / 10_000.0 }).collect()
    }

    /// Adds estimation noise like a real hum extraction (about ±1 mHz) and a clock bias.
    fn as_recording(x: &[f64], bias: f64, seed: u64) -> Vec<f64> {
        let mut r = seed;
        x.iter()
            .map(|v| {
                r ^= r << 13;
                r ^= r >> 7;
                r ^= r << 17;
                v + bias + 0.002 * ((r as f64 / u64::MAX as f64) - 0.5)
            })
            .collect()
    }

    #[test]
    fn finds_a_five_minute_recording_in_six_hours_of_real_grid() {
        let grid = real_grid();
        let at = 11_111;
        let mut rec = as_recording(&grid[at..at + 300], 0.004, 1);
        rec[17] = f64::NAN;
        rec[200] = f64::NAN;
        let r = scan(&rec, &grid, 3);
        assert_eq!(r.candidates[0].offset, at);
        assert!(r.candidates[0].corr > 0.98, "{}", r.candidates[0].corr);
        assert!((r.candidates[0].bias + 0.004).abs() < 5e-4);
        assert!(r.candidates[1].rmse > 3.0 * r.candidates[0].rmse, "{} vs {}", r.candidates[0].rmse, r.candidates[1].rmse);
    }

    #[test]
    fn gaps_in_the_reference_are_tolerated_but_big_holes_are_skipped() {
        let mut grid = real_grid();
        for v in grid.iter_mut().skip(1_000).take(3_000) {
            *v = f64::NAN;
        }
        grid[15_050] = f64::NAN;
        let rec = as_recording(&grid[15_000..15_300], 0.0, 2);
        let r = scan(&rec, &grid, 1);
        assert_eq!(r.candidates[0].offset, 15_000);
    }

    #[test]
    fn a_cut_shows_up_as_a_shifted_segment() {
        let grid = real_grid();
        // A 10-minute recording starting at 5000 with 45 s removed after its 300th second.
        let mut truth: Vec<f64> = grid[5_000..5_300].to_vec();
        truth.extend_from_slice(&grid[5_345..5_645]);
        let rec = as_recording(&truth, 0.0, 3);
        let segs = segments(&rec, &grid, 5_000, 60, 120);
        let states: Vec<(usize, SegmentState)> = segs.iter().map(|s| (s.start, s.state.clone())).collect();
        assert!(segs.iter().filter(|s| s.start + s.len <= 300).all(|s| matches!(s.state, SegmentState::Aligned | SegmentState::Unclear)), "{states:?}");
        assert!(segs.iter().filter(|s| s.start >= 300).any(|s| s.state == SegmentState::Shifted(45)), "{states:?}");
        assert!(!segs.iter().filter(|s| s.start >= 300).any(|s| s.state == SegmentState::Aligned), "{states:?}");
    }

    #[test]
    fn a_cut_is_rebuilt_into_two_pieces_with_the_cut_located() {
        let grid = real_grid();
        let mut truth: Vec<f64> = grid[5_000..5_300].to_vec();
        truth.extend_from_slice(&grid[5_345..5_645]);
        let rec = as_recording(&truth, 0.0, 3);
        // Whatever the global match picked, the rebuild must find both placements.
        let best = scan(&rec, &grid, 1).candidates[0].offset;
        let segs = segments(&rec, &grid, best, 60, 240);
        let p = reconstruct(&rec, &grid, best, &segs);
        assert_eq!(p.len(), 2, "{p:?}");
        assert_eq!(p[0].align, 5_000);
        assert_eq!(p[1].align, 5_045);
        assert!(p[0].to.abs_diff(300) <= 3, "cut placed at {}", p[0].to);
        assert!(p[0].uniqueness > 2.0 && p[1].uniqueness > 2.0, "{p:?}");
    }

    #[test]
    fn an_untouched_recording_is_clean() {
        let grid = real_grid();
        let rec = as_recording(&grid[9_000..9_900], 0.002, 4);
        let segs = segments(&rec, &grid, 9_000, 60, 120);
        assert!(segs.iter().all(|s| matches!(s.state, SegmentState::Aligned | SegmentState::Unclear)));
        assert!(segs.iter().filter(|s| s.state == SegmentState::Aligned).count() * 10 >= segs.len() * 8);
    }
}
