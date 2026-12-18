#![expect(dead_code, reason = "scaffold stubs until db-crypto implements them")]

use crate::types::Secret;

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("malformed enc:v1 envelope")]
    Malformed,
    #[error("no derived key could decrypt the value")]
    Decrypt,
    #[error("encryption failed")]
    Encrypt,
}

pub struct FieldCipher {
    primary: [u8; 32],
    fallbacks: Vec<[u8; 32]>,
}

impl FieldCipher {
    pub fn new(_secret: &Secret) -> Self {
        todo!("db-crypto: scrypt(secret, \"omniroute-field-encryption-v1\") primary + legacy sha256-salt fallback")
    }

    pub fn encrypt(&self, _plaintext: &str) -> Result<String, CryptoError> {
        todo!("db-crypto")
    }

    pub fn decrypt(&self, _value: &str) -> Result<String, CryptoError> {
        todo!("db-crypto: passthrough when value lacks the enc:v1: prefix")
    }
}
