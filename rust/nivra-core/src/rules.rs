//! An accepted strategy report binds both fingerprints. Keep each source list
//! beside its rules so changes to covered rules invalidate existing reports.

use sha2::{Digest, Sha256};

/// The sources one module owns, in hashing order.
type Owned = &'static [&'static [u8]];

/// Quote admission, fills, cash, protection and the tape decoding that feeds
/// them: what a replay report and a tape manifest bind to.
const ENGINE: &[Owned] = &[
    crate::market::SOURCES,
    crate::execution::SOURCES,
    crate::finance::SOURCES,
    crate::historical::SOURCES,
    crate::risk::SOURCES,
    crate::sleeve::SOURCES,
];

/// The core contracts the CLI's strategy adapter reads. The adapter mixes this one
/// digest into its own, so it never names a core path.
const CONTRACT: &[Owned] = &[
    crate::decision::SOURCES,
    crate::historical::SOURCES,
    crate::sleeve::SOURCES,
    crate::strategy::SOURCES,
];

fn fingerprint<'a>(sources: impl IntoIterator<Item = &'a [u8]>) -> String {
    let mut hash = Sha256::new();
    for source in sources {
        hash.update((source.len() as u64).to_be_bytes());
        hash.update(source);
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The identity of this build's execution rules.
pub fn engine_fingerprint() -> String {
    fingerprint(ENGINE.iter().flat_map(|sources| sources.iter().copied()))
}

/// The core half of the CLI strategy adapter's identity.
pub fn contract_fingerprint() -> String {
    fingerprint(CONTRACT.iter().flat_map(|sources| sources.iter().copied()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_freshness_limit_change_alone_changes_the_engine_identity() {
        let market = crate::market::SOURCES[0];
        let text = std::str::from_utf8(market).unwrap();
        let (before, declaration) = text.split_once("pub const MAX_FINANCIAL_AGE:").unwrap();
        let (_, after) = declaration.split_once(';').unwrap();
        let newer_limit = crate::market::MAX_FINANCIAL_AGE.as_millis() + 1;
        let changed = format!(
            "{before}pub const MAX_FINANCIAL_AGE: Duration = Duration::from_millis({newer_limit});{after}"
        );
        let changed_sources = ENGINE
            .iter()
            .flat_map(|sources| sources.iter().copied())
            .map(|source| {
                if source == market {
                    changed.as_bytes()
                } else {
                    source
                }
            });
        assert_ne!(fingerprint(changed_sources), engine_fingerprint());
    }
}
