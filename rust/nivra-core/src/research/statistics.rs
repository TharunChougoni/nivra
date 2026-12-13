use chrono::{Datelike, NaiveDate};
use std::borrow::Cow;

pub const CORRELATION_THRESHOLD: f64 = 0.90;
// Production curves are already in strict date order. Normalize only
// unordered input, preserving the last observation for duplicate dates.
type Returns<'a> = Cow<'a, [(NaiveDate, f64)]>;
fn ordered(rows: &[(NaiveDate, f64)]) -> Returns<'_> {
    if rows.windows(2).all(|p| p[0].0 < p[1].0) {
        return Cow::Borrowed(rows);
    }
    let mut sorted = rows.to_vec();
    sorted.sort_by_key(|r| r.0);
    sorted.reverse();
    sorted.dedup_by_key(|r| r.0);
    sorted.reverse();
    Cow::Owned(sorted)
}
fn correlation(a: &[(NaiveDate, f64)], b: &[(NaiveDate, f64)]) -> Option<f64> {
    let (mut x, mut y, mut xx, mut yy, mut xy, mut n) = (0., 0., 0., 0., 0., 0.);
    let mut right = b.iter().peekable();
    for &(date, v) in a {
        while right.peek().is_some_and(|r| r.0 < date) {
            right.next();
        }
        let Some(&(_, w)) = right.next_if(|r| r.0 == date) else {
            continue;
        };
        n += 1.;
        let dx = v - x;
        let dy = w - y;
        x += dx / n;
        y += dy / n;
        xx += dx * (v - x);
        yy += dy * (w - y);
        xy += dx * (w - y);
    }
    (n >= 2. && xx > 0. && yy > 0.).then(|| xy / (xx * yy).sqrt())
}

/// Connected components, each named by its smallest candidate id.
pub fn cluster_returns(
    series: &[(i64, Vec<(NaiveDate, f64)>)],
    corr_threshold: f64,
) -> Vec<Vec<i64>> {
    let rows: Vec<Returns<'_>> = series.iter().map(|(_, v)| ordered(v)).collect();
    let mut seen = vec![false; series.len()];
    let mut groups = Vec::new();
    for i in 0..series.len() {
        if seen[i] {
            continue;
        }
        let mut stack = vec![i];
        seen[i] = true;
        let mut group = Vec::new();
        while let Some(j) = stack.pop() {
            group.push(series[j].0);
            for k in 0..series.len() {
                if !seen[k] && correlation(&rows[j], &rows[k]).is_some_and(|r| r > corr_threshold) {
                    seen[k] = true;
                    stack.push(k)
                }
            }
        }
        group.sort_unstable();
        groups.push(group);
    }
    groups.sort();
    groups
}

/// Rows are equal-weight blocks, columns are variants. Rank by mean block
/// return. Average tied winners and use midranks out of sample.
pub fn pbo_cscv(fold_candidate_returns: &[Vec<f64>]) -> Option<f64> {
    let rows = fold_candidate_returns;
    let n = rows.len();
    let m = rows.first()?.len();
    if m < 8
        || !n.is_multiple_of(2)
        || rows
            .iter()
            .any(|r| r.len() != m || r.iter().any(|x| !x.is_finite()))
    {
        return None;
    }
    let k = n / 2;
    let mut train: Vec<_> = (0..k).collect();
    let (mut losses, mut splits) = (0., 0.);
    loop {
        let mut inside = vec![0.; m];
        let mut outside = vec![0.; m];
        for (i, row) in rows.iter().enumerate() {
            let sums = if train.binary_search(&i).is_ok() {
                &mut inside
            } else {
                &mut outside
            };
            for (s, v) in sums.iter_mut().zip(row) {
                *s += v;
            }
        }
        if inside.iter().chain(&outside).any(|x| !x.is_finite()) {
            return None;
        }
        let best = inside.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let (mut bad, mut winners) = (0., 0.);
        for (i, &score) in inside.iter().enumerate() {
            if score != best {
                continue;
            }
            winners += 1.;
            let below = outside.iter().filter(|&&x| x < outside[i]).count();
            let tied = outside.iter().filter(|&&x| x == outside[i]).count();
            if 2 * below + tied <= m {
                bad += 1.;
            }
        }
        losses += bad / winners;
        splits += 1.;
        let Some(pos) = (0..k).rev().find(|&j| train[j] < n - k + j) else {
            break;
        };
        train[pos] += 1;
        for j in pos + 1..k {
            train[j] = train[j - 1] + 1
        }
    }
    Some(losses / splits)
}

/// One-sided percentile bound. Resample whole ISO weeks and divide by
/// sampled sessions so short weeks do not receive extra weight.
pub fn weekly_lower_bound(daily: &[(NaiveDate, f64)], alpha: f64) -> Option<f64> {
    if !(alpha > 0. && alpha < 0.5) || daily.windows(2).any(|p| p[0].0 >= p[1].0) {
        return None;
    }
    let mut weeks = Vec::new();
    for block in daily.chunk_by(|a, b| a.0.iso_week() == b.0.iso_week()) {
        let sum = block.iter().map(|r| r.1).sum::<f64>();
        if !sum.is_finite() {
            return None;
        }
        weeks.push((sum, block.len()));
    }
    if weeks.len() < 8 {
        return None;
    }
    let mut seed = 42_u64;
    let mut draws = vec![0.; 10000];
    for draw in &mut draws {
        let mut count = 0;
        for _ in &weeks {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let (net, len) = weeks[((seed >> 32) as usize) % weeks.len()];
            *draw += net;
            count += len;
        }
        *draw /= count as f64;
    }
    let index = (alpha * draws.len() as f64).floor() as usize;
    Some(*draws.select_nth_unstable_by(index, f64::total_cmp).1)
}
