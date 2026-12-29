use crate::conventions::{eip191_hash_message, public_key_address};
use k256::ecdsa::SigningKey;
use web3::types::Address;

#[derive(Clone)]
pub(crate) struct PrivateKeySigner {
    key: SigningKey,
    address: Address,
}

impl PrivateKeySigner {
    pub(crate) fn from_slice(bytes: &[u8]) -> Result<Self, k256::ecdsa::Error> {
        let key = SigningKey::from_slice(bytes)?;
        let address = public_key_address(key.verifying_key());
        Ok(Self { key, address })
    }

    pub(crate) fn address(&self) -> Address {
        self.address
    }

    pub(crate) fn sign_message(&self, message: &[u8]) -> Result<[u8; 65], k256::ecdsa::Error> {
        self.sign_hash_sync(&eip191_hash_message(message))
    }

    pub(crate) fn sign_hash_sync(&self, hash: &[u8; 32]) -> Result<[u8; 65], k256::ecdsa::Error> {
        let (signature, recovery_id) = self.key.sign_prehash_recoverable(hash)?;
        let mut bytes = [0; 65];
        bytes[..64].copy_from_slice(&signature.to_bytes());
        bytes[64] = 27 + u8::from(recovery_id.is_y_odd());
        Ok(bytes)
    }
}
