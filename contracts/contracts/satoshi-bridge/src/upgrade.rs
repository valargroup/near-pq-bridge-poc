use crate::near_expect::NearExpect;
use crate::{env, near, Contract, ContractExt, VersionedContractData};

#[near]
impl Contract {
    /// A method to migrate a state during the contract upgrade.
    /// Can only be called after upgrade method.
    #[private]
    #[init(ignore_state)]
    pub fn migrate_state() -> Self {
        let mut contract: Contract = env::state_read().near_expect("NOT INIT");
        contract.data = match contract.data {
            VersionedContractData::V0(data) => VersionedContractData::Current(data.into()),
            VersionedContractData::V1(data) => VersionedContractData::Current(data.into()),
            VersionedContractData::V2(data) => VersionedContractData::Current(data.into()),
            VersionedContractData::V3(data) => VersionedContractData::Current(data.into()),
            VersionedContractData::V4(data) => VersionedContractData::Current(data.into()),
            VersionedContractData::V5(data) => VersionedContractData::Current(data.into()),
            VersionedContractData::V6(data) => VersionedContractData::Current(data.into()),
            VersionedContractData::V7(data) => VersionedContractData::Current(data.into()),
            VersionedContractData::Current(data) => VersionedContractData::Current(data),
        };
        contract
    }

    /// Returns semver of this contract.
    pub fn get_version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }
}
