//! Which subscription the assistant runs on: the one the user chose, or with
//! "auto" the first in their order that has usage left.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::Provider;

/// How long a spent limit is taken to last when the CLI does not say.
const UNKNOWN_RESET: Duration = Duration::from_secs(60 * 60);

/// The `provider` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Choice {
    Auto,
    #[serde(untagged)]
    Only(Provider),
}

impl Choice {
    pub fn name(self) -> &'static str {
        match self {
            Choice::Auto => "auto",
            Choice::Only(p) => p.name(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Block {
    /// The usage limit is spent until then.
    Limit(SystemTime),
    /// Not installed or not logged in. Only the user can change that.
    Unusable(&'static str),
}

/// What is known about the subscriptions that cannot be used right now.
#[derive(Debug, Default)]
pub struct Availability(HashMap<Provider, Block>);

impl Availability {
    /// `p` has no usage left until `resets_at` (Unix seconds).
    pub fn limit(&mut self, p: Provider, resets_at: Option<u64>, now: SystemTime) {
        let until = resets_at
            .map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s))
            .filter(|t| *t > now)
            .unwrap_or(now + UNKNOWN_RESET);
        self.0.insert(p, Block::Limit(until));
    }

    pub fn unusable(&mut self, p: Provider, why: &'static str) {
        self.0.insert(p, Block::Unusable(why));
    }

    /// Forget what was wrong with `p`.
    pub fn clear(&mut self, p: Provider) {
        self.0.remove(&p);
    }

    /// Try every subscription again that was not installed or logged in.
    pub fn retry_unusable(&mut self) {
        self.0.retain(|_, b| matches!(b, Block::Limit(_)));
    }

    /// Why `p` cannot be used now ("limit reached, resets in 2h 10m").
    pub fn problem(&self, p: Provider, now: SystemTime) -> Option<String> {
        match self.0.get(&p)? {
            Block::Unusable(why) => Some(why.to_string()),
            Block::Limit(until) => {
                let left = until.duration_since(now).ok().filter(|d| !d.is_zero())?;
                Some(format!("limit reached, resets in {}", duration(left)))
            }
        }
    }

    /// The subscription to use now; `None` when "auto" finds none.
    pub fn pick(&self, choice: Choice, order: &[Provider], now: SystemTime) -> Option<Provider> {
        match choice {
            Choice::Only(p) => Some(p),
            Choice::Auto => order.iter().copied().find(|p| self.problem(*p, now).is_none()),
        }
    }
}

/// `2h 10m`, `3d 4h`, `5m`; rounded up to a whole minute.
fn duration(d: Duration) -> String {
    let m = d.as_secs().div_ceil(60);
    match (m / 1440, m / 60 % 24, m % 60) {
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

#[cfg(test)]
mod tests {
    use super::Provider::{Claude, Codex};
    use super::*;

    #[test]
    fn auto_takes_the_first_with_usage_left_and_returns_after_the_reset() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut a = Availability::default();
        let pick = |a: &Availability, now| a.pick(Choice::Auto, &[Claude, Codex], now);
        assert_eq!(pick(&a, now), Some(Claude));

        a.limit(Claude, Some(1_000_000 + 7800), now);
        assert_eq!(pick(&a, now), Some(Codex));
        assert_eq!(a.problem(Claude, now).unwrap(), "limit reached, resets in 2h 10m");
        assert_eq!(a.pick(Choice::Only(Claude), &[Claude, Codex], now), Some(Claude));

        a.unusable(Codex, "not logged in");
        assert_eq!(pick(&a, now), None);
        assert_eq!(pick(&a, now + Duration::from_secs(7800)), Some(Claude));
        a.retry_unusable();
        assert_eq!(pick(&a, now), Some(Codex));
    }

    /// A reset time that has passed must not make "auto" try it again at once.
    #[test]
    fn a_stale_reset_time_still_blocks() {
        let now = SystemTime::now();
        let mut a = Availability::default();
        a.limit(Claude, Some(1), now);
        assert_eq!(a.pick(Choice::Auto, &[Claude], now), None);
    }
}
