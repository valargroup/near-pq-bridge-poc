use crate::near_expect::NearExpect;
use crate::{env, network::Address, BtcPublicKey, Contract};

use k256::elliptic_curve::{
    bigint::ArrayEncoding,
    sec1::{FromEncodedPoint, ToEncodedPoint},
    PrimeField,
};
use sha3::{Digest, Sha3_256};

const EPSILON_DERIVATION_PREFIX: &str = "near-mpc-recovery v0.1.0 epsilon derivation:";

fn near_public_key_to_affine_point(pk: near_sdk::PublicKey) -> k256::AffinePoint {
    let mut bytes = pk.into_bytes();
    bytes[0] = 0x04;
    let point = k256::EncodedPoint::from_bytes(bytes).near_expect("Invalid MPC public key");
    Option::from(k256::AffinePoint::from_encoded_point(&point))
        .near_expect("Invalid MPC public key")
}

fn derive_key(public_key: k256::AffinePoint, epsilon: k256::Scalar) -> k256::AffinePoint {
    (k256::ProjectivePoint::GENERATOR * epsilon + public_key).to_affine()
}

fn derive_epsilon(account_id: &str, path: &str) -> k256::Scalar {
    let derivation_path = format!("{EPSILON_DERIVATION_PREFIX}{},{}", account_id, path);
    let mut hasher = Sha3_256::new();
    hasher.update(derivation_path);
    let hash: [u8; 32] = hasher.finalize().into();
    let bytes = k256::U256::from_be_slice(hash.as_slice());
    Option::from(k256::Scalar::from_repr(bytes.to_be_byte_array()))
        .near_expect("Derived epsilon value falls outside of the field")
}

impl Contract {
    pub fn get_public_key_by_path(&self, path: String) -> String {
        let public_key_bytes = self.generate_public_key(&path);
        let uncompressed_btc_public_key =
            BtcPublicKey::from_slice(&public_key_bytes).near_expect("Invalid public key bytes");

        uncompressed_btc_public_key.inner.to_string()
    }
}

impl Contract {
    pub fn generate_public_key(&self, path: &str) -> Vec<u8> {
        let mpc_pk = near_public_key_to_affine_point(
            self.internal_config()
                .chain_signatures_root_public_key
                .clone()
                .near_expect("Missing chain_signatures_root_public_key"),
        );
        let epsilon = derive_epsilon(env::current_account_id().as_ref(), path);
        let user_pk = derive_key(mpc_pk, epsilon);
        let user_pk_encoded_point = user_pk.to_encoded_point(false);
        user_pk_encoded_point.as_bytes().to_vec()
    }

    pub fn generate_btc_public_key(&self, path: &str) -> BtcPublicKey {
        let public_key_bytes = self.generate_public_key(path);
        let uncompressed_btc_public_key =
            BtcPublicKey::from_slice(&public_key_bytes).near_expect("Invalid public key bytes");
        uncompressed_btc_public_key
            .inner
            .to_string()
            .parse()
            .near_expect("ERR_INVALID_PUBLIC_KEY")
    }

    pub fn generate_utxo_chain_address(&self, path: &str) -> Address {
        let btc_public_key = self.generate_btc_public_key(path);
        Address::from_pubkey(self.internal_config().chain.clone(), btc_public_key)
            .near_expect("Invalid public key")
    }
}

#[cfg(test)]
mod tests {
    use super::{derive_epsilon, derive_key, near_public_key_to_affine_point};
    use k256::elliptic_curve::sec1::ToEncodedPoint;
    use near_sdk::PublicKey;
    use std::str::FromStr;

    const MPC_PK: &str = "secp256k1:4NfTiv3UsGahebgTaHyD9vF8KYKMBnfd6kh94mK6xv8fGBiJB8TBtFMP5WWXz6B89Ac1fbpzPwAvoyQebemHFwx3";

    #[test]
    fn test_near_public_key_to_affine_point_matches_crypto_shared() {
        let pk = PublicKey::from_str(MPC_PK).unwrap();
        let local = near_public_key_to_affine_point(pk.clone());
        let original = crypto_shared::near_public_key_to_affine_point(pk);
        assert_eq!(
            local.to_encoded_point(false).as_bytes(),
            original.to_encoded_point(false).as_bytes()
        );
    }

    #[test]
    fn test_derive_key_matches_crypto_shared() {
        let pk = PublicKey::from_str(MPC_PK).unwrap();
        let mpc_pk = crypto_shared::near_public_key_to_affine_point(pk.clone());
        for account_id in ["test.near", "zcash_connector-20250714-143829.testnet"] {
            for path in ["", "bitcoin-1", "a3f1c0de", "user.near:deposit:42"] {
                let epsilon = derive_epsilon(account_id, path);
                let local = derive_key(near_public_key_to_affine_point(pk.clone()), epsilon);
                let original = crypto_shared::derive_key(mpc_pk, epsilon);
                assert_eq!(
                    local.to_encoded_point(false).as_bytes(),
                    original.to_encoded_point(false).as_bytes(),
                    "mismatch for account {account_id}, path {path:?}"
                );
            }
        }
    }

    #[test]
    fn test_derive_epsilon_matches_crypto_shared() {
        let account_id = "test.near";
        let path = "bitcoin-1";
        let local = derive_epsilon(account_id, path);
        let v1_id: near_account_id_v1::AccountId = account_id.parse().unwrap();
        let original = crypto_shared::derive_epsilon(&v1_id, path);
        assert_eq!(local.to_bytes(), original.to_bytes());
    }
}
