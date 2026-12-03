use crate::{
    market::{OptionCatalog, OptionContract, PaperMandate},
    time::ExchangeDate,
};
use serde::{Deserialize, Serialize};

/// Dated terms offered to an options entry writer before it emits an intent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptionEntryTerms {
    mandate: PaperMandate,
    session: ExchangeDate,
    contract: OptionContract,
}

impl OptionEntryTerms {
    pub fn capture(catalog: &OptionCatalog, key: &str) -> Option<Self> {
        let contract = catalog.contract(key)?;
        (contract.weekly && contract.expiry > catalog.session).then(|| Self {
            mandate: PaperMandate::NiftyOptionLong,
            session: catalog.session,
            contract: contract.clone(),
        })
    }

    pub fn matches(
        &self,
        catalog: Option<&OptionCatalog>,
        session: ExchangeDate,
        key: &str,
    ) -> bool {
        self.session == session
            && catalog
                .and_then(|catalog| Self::capture(catalog, key))
                .as_ref()
                == Some(self)
    }
}
