use super::*;
use crate::time::{ist_date_opt, ist_midnight_ms};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct ResearchNight {
    pub night_id: NaiveDate,
    pub kind: NightKind,
    pub open_ms: i64,
    pub close_ms: i64,
}
impl ResearchNight {
    /// The caller supplies the exchange calendar, including special sessions.
    pub fn at(
        now_ms: i64,
        start_minute: u32,
        stop_minute: u32,
        is_session: impl FnOnce(NaiveDate) -> bool,
    ) -> Option<Self> {
        if stop_minute >= 1440 || start_minute >= 1440 || start_minute < stop_minute {
            return None;
        }
        let stop = i64::from(stop_minute) * 60000;
        let night_id = ist_date_opt(now_ms.checked_sub(stop)?)?;
        let midnight = ist_midnight_ms(night_id);
        let (kind, offset) = if is_session(night_id) {
            (NightKind::AfterSession, i64::from(start_minute) * 60000)
        } else {
            (NightKind::NonSession, stop)
        };
        Some(Self {
            night_id,
            kind,
            open_ms: midnight + offset,
            close_ms: midnight + 86400000 + stop,
        })
    }
}
#[derive(Clone, Copy, Default, Debug)]
pub struct ArenaDeficit {
    pub ready: bool,
    pub no_eligible: bool,
    pub free_forward_slots: u32,
    pub recent_demotion: bool,
    pub ucb_pass_rate: f64,
    pub exhaustion_penalty: f64,
}
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArenaQuota {
    pub explore: u32,
    pub compute_ms: u64,
}

/// Input and output follow ArenaId::ALL. When the budget cannot cover the floor,
/// the highest priorities go first. Integer remainders break ties in arena order.
pub fn allocate(
    deficits: &[ArenaDeficit; 5],
    total_explore: u32,
    total_compute_ms: u64,
) -> [ArenaQuota; 5] {
    let mut ready: Vec<_> = (0..5).filter(|&i| deficits[i].ready).collect();
    let weights = deficits.map(|d| {
        let score = 3. * u8::from(d.no_eligible) as f64
            + 2. * f64::from(d.free_forward_slots)
            + u8::from(d.recent_demotion) as f64
            + d.ucb_pass_rate
            - d.exhaustion_penalty;
        (score.max(0.) * 1e6).round() as u64
    });
    ready.sort_by_key(|&i| std::cmp::Reverse(weights[i]));
    let mut out = [ArenaQuota::default(); 5];
    let floor = ready.len().min(total_explore as usize);
    ready.truncate(floor);
    if floor == 0 {
        return out;
    }
    let distribute = |total: u64| {
        let mut shares = [0u64; 5];
        let sum: u128 = ready.iter().map(|&i| u128::from(weights[i])).sum();
        let divisor = if sum == 0 { floor as u128 } else { sum };
        let mut residues = Vec::new();
        for &i in &ready {
            let product = u128::from(total) * if sum == 0 { 1 } else { u128::from(weights[i]) };
            shares[i] = (product / divisor) as u64;
            residues.push((std::cmp::Reverse(product % divisor), i));
        }
        residues.sort();
        for (_, i) in residues
            .into_iter()
            .take((total - shares.iter().sum::<u64>()) as usize)
        {
            shares[i] += 1
        }
        shares
    };
    let extra = distribute(u64::from(total_explore) - floor as u64);
    let compute_floor = total_compute_ms.min(floor as u64);
    let compute = distribute(total_compute_ms - compute_floor);
    for (rank, i) in ready.into_iter().enumerate() {
        out[i] = ArenaQuota {
            explore: 1 + extra[i] as u32,
            compute_ms: compute[i] + u64::from(rank < compute_floor as usize),
        }
    }
    out
}
