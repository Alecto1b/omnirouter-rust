use aes_gcm::aead::array::Array;
use aes_gcm::aead::array::typenum::U16;
use aes_gcm::aead::{Aead, Generate};
use aes_gcm::aes::Aes256;
use aes_gcm::{AesGcm, KeyInit, Nonce};
use scrypt::{Params, scrypt};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use omniroute_core::types::Secret;

const ENVELOPE_PREFIX: &str = "enc:v1:";
const STATIC_SALT: &[u8] = b"omniroute-field-encryption-v1";
const SCRYPT_LOG_N: u8 = 14;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;
const IV_LEN: usize = 16;
const TAG_LEN: usize = 16;

const PROVIDER_SPECIFIC_SECRET_FIELDS: &[&str] = &[
    "clientSecret",
    "accessToken",
    "refreshToken",
    "idToken",
    "apiKey",
    "secretAccessKey",
    "awsSecretAccessKey",
    "sessionToken",
    "awsSessionToken",
    "extraApiKeys",
    "copilotToken",
    "dcaToken",
    "recaptchaV3Token",
    "token",
    "access_token",
    "refresh_token",
    "jwt",
    "consoleApiKey",
    "billingPortalUrl",
];

type Aes256GcmIv16 = AesGcm<Aes256, U16>;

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
    pub fn new(secret: &Secret) -> Self {
        let raw = secret.expose();
        let primary = derive_static_key(raw.as_bytes());
        let mut fallbacks = vec![derive_legacy_dynamic_key(raw.as_bytes())];

        if let Some((before_eq, _)) = raw.split_once('=') {
            let trimmed = before_eq.trim();
            if !trimmed.is_empty() && trimmed != raw {
                fallbacks.push(derive_static_key(trimmed.as_bytes()));
                fallbacks.push(derive_legacy_dynamic_key(trimmed.as_bytes()));
            }
        }

        Self { primary, fallbacks }
    }

    pub fn encrypt(&self, plaintext: &str) -> Result<String, CryptoError> {
        if plaintext.is_empty() || plaintext.starts_with(ENVELOPE_PREFIX) {
            return Ok(plaintext.to_owned());
        }

        let cipher = Aes256GcmIv16::new(&Array(self.primary));
        let nonce: Nonce<U16> = Nonce::<U16>::generate();
        let combined = cipher
            .encrypt(&nonce, plaintext.as_bytes())
            .map_err(|_| CryptoError::Encrypt)?;

        if combined.len() < TAG_LEN {
            return Err(CryptoError::Encrypt);
        }

        let (ciphertext, tag) = combined.split_at(combined.len() - TAG_LEN);
        Ok(format!(
            "{ENVELOPE_PREFIX}{}:{}:{}",
            hex::encode(nonce.as_slice()),
            hex::encode(ciphertext),
            hex::encode(tag)
        ))
    }

    pub fn decrypt(&self, value: &str) -> Result<String, CryptoError> {
        if !value.starts_with(ENVELOPE_PREFIX) {
            return Ok(value.to_owned());
        }

        let body = &value[ENVELOPE_PREFIX.len()..];
        let mut parts = body.split(':');
        let (Some(iv_hex), Some(ct_hex), Some(tag_hex), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(CryptoError::Malformed);
        };

        let iv_bytes = hex::decode(iv_hex).map_err(|_| CryptoError::Malformed)?;
        let ct_bytes = hex::decode(ct_hex).map_err(|_| CryptoError::Malformed)?;
        let tag_bytes = hex::decode(tag_hex).map_err(|_| CryptoError::Malformed)?;

        let iv: [u8; IV_LEN] = iv_bytes.try_into().map_err(|_| CryptoError::Malformed)?;
        if tag_bytes.len() != TAG_LEN {
            return Err(CryptoError::Malformed);
        }

        let mut combined = Vec::with_capacity(ct_bytes.len() + TAG_LEN);
        combined.extend_from_slice(&ct_bytes);
        combined.extend_from_slice(&tag_bytes);

        let nonce = Array(iv);
        for key in std::iter::once(&self.primary).chain(self.fallbacks.iter()) {
            let cipher = Aes256GcmIv16::new(&Array(*key));
            if let Ok(plaintext) = cipher.decrypt(&nonce, combined.as_slice()) {
                return String::from_utf8(plaintext).map_err(|_| CryptoError::Decrypt);
            }
        }

        Err(CryptoError::Decrypt)
    }

    pub fn decrypt_provider_specific_data(
        &self,
        data: &Map<String, Value>,
    ) -> Result<Map<String, Value>, CryptoError> {
        transform_provider_specific_data(data, |s| self.decrypt(s))
    }

    pub fn encrypt_provider_specific_data(
        &self,
        data: &Map<String, Value>,
    ) -> Result<Map<String, Value>, CryptoError> {
        transform_provider_specific_data(data, |s| self.encrypt(s))
    }
}

pub fn looks_encrypted(value: &str) -> bool {
    value.starts_with(ENVELOPE_PREFIX)
}

fn transform_provider_specific_data<F>(
    data: &Map<String, Value>,
    transform: F,
) -> Result<Map<String, Value>, CryptoError>
where
    F: Fn(&str) -> Result<String, CryptoError>,
{
    let mut output = Map::with_capacity(data.len());
    for (key, value) in data {
        if !PROVIDER_SPECIFIC_SECRET_FIELDS.contains(&key.as_str()) {
            output.insert(key.clone(), value.clone());
            continue;
        }
        let mapped = match value {
            Value::String(s) if !s.is_empty() => Value::String(transform(s)?),
            Value::Array(items) => {
                let mut next_items = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        Value::String(s) if !s.is_empty() => {
                            next_items.push(Value::String(transform(s)?));
                        }
                        other => next_items.push(other.clone()),
                    }
                }
                Value::Array(next_items)
            }
            other => other.clone(),
        };
        output.insert(key.clone(), mapped);
    }
    Ok(output)
}

fn derive_static_key(secret: &[u8]) -> [u8; 32] {
    derive_scrypt_key(secret, STATIC_SALT)
}

fn derive_legacy_dynamic_key(secret: &[u8]) -> [u8; 32] {
    let hash = Sha256::digest(secret);
    derive_scrypt_key(secret, &hash[..16])
}

fn derive_scrypt_key(secret: &[u8], salt: &[u8]) -> [u8; 32] {
    let params = Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P)
        .expect("static scrypt parameters (N=16384, r=8, p=1) are valid");
    let mut key = [0u8; 32];
    scrypt(secret, salt, &params, &mut key).expect("32-byte scrypt output length is valid");
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encrypt_with_raw_key(key: [u8; 32], plaintext: &str) -> String {
        let cipher = Aes256GcmIv16::new(&Array(key));
        let nonce: Nonce<U16> = Nonce::<U16>::generate();
        let combined = cipher.encrypt(&nonce, plaintext.as_bytes()).unwrap();
        let (ct, tag) = combined.split_at(combined.len() - TAG_LEN);
        format!(
            "{ENVELOPE_PREFIX}{}:{}:{}",
            hex::encode(nonce.as_slice()),
            hex::encode(ct),
            hex::encode(tag)
        )
    }

    #[test]
    fn opens_node_webcrypto_compatible_static_and_legacy_fixtures() {
        // Produced by Node crypto.scryptSync + createCipheriv("aes-256-gcm", key, iv).
        let cipher = FieldCipher::new(&Secret::new("omniroute-synthetic-fixture-key"));
        for encoded in [
            "enc:v1:000102030405060708090a0b0c0d0e0f:3c5c0b03997f7112967ac53da0f6369985c8:d49d8dbf9e2547c1de5830fbd638c2ac",
            "enc:v1:000102030405060708090a0b0c0d0e0f:cdb84378a07c2c850759adb4c78fe8f65ee2:74ac2b5c4a5357ba6f3e1e3ac82250f5",
        ] {
            assert_eq!(cipher.decrypt(encoded).unwrap(), "fixture: tré 🚦");
        }
    }

    #[test]
    fn round_trip_encrypt_decrypt() {
        let cipher = FieldCipher::new(&Secret::new("synthetic-test-encryption-key-01"));
        let plaintext = "tok_test_value_1234567890";
        let encrypted = cipher.encrypt(plaintext).unwrap();
        assert!(encrypted.starts_with(ENVELOPE_PREFIX));
        let parts: Vec<&str> = encrypted[ENVELOPE_PREFIX.len()..].split(':').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].len(), 32);
        assert_eq!(parts[2].len(), 32);

        let decrypted = cipher.decrypt(&encrypted).unwrap();
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn does_not_double_encrypt_and_passes_plaintext_through() {
        let cipher = FieldCipher::new(&Secret::new("synthetic-test-encryption-key-02"));
        assert_eq!(
            cipher.decrypt("plain-legacy-token").unwrap(),
            "plain-legacy-token"
        );

        let encrypted = cipher.encrypt("hello-world").unwrap();
        let re_encrypted = cipher.encrypt(&encrypted).unwrap();
        assert_eq!(encrypted, re_encrypted);
    }

    #[test]
    fn decrypts_legacy_dynamic_salt_envelope() {
        let secret = Secret::new("synthetic-legacy-key");
        let cipher = FieldCipher::new(&secret);
        let legacy_key = derive_legacy_dynamic_key(secret.expose().as_bytes());
        let legacy_ct = encrypt_with_raw_key(legacy_key, "legacy-secret-value");

        assert_eq!(cipher.decrypt(&legacy_ct).unwrap(), "legacy-secret-value");
    }

    #[test]
    fn rejects_wrong_key_and_malformed_envelopes() {
        let cipher_a = FieldCipher::new(&Secret::new("synthetic-key-a"));
        let cipher_b = FieldCipher::new(&Secret::new("synthetic-key-b"));
        let ct = cipher_a.encrypt("secret").unwrap();

        assert!(matches!(cipher_b.decrypt(&ct), Err(CryptoError::Decrypt)));
        assert!(matches!(
            cipher_a.decrypt("enc:v1:bad"),
            Err(CryptoError::Malformed)
        ));
        assert!(matches!(
            cipher_a.decrypt("enc:v1:00:aa:bb"),
            Err(CryptoError::Malformed)
        ));
    }

    #[test]
    fn provider_specific_data_encrypts_and_decrypts_client_secret() {
        let cipher = FieldCipher::new(&Secret::new("synthetic-psd-key"));
        let mut psd = Map::new();
        psd.insert(
            "clientId".to_owned(),
            Value::String("client-123".to_owned()),
        );
        psd.insert(
            "clientSecret".to_owned(),
            Value::String("super-secret-value".to_owned()),
        );
        psd.insert("region".to_owned(), Value::String("us-east-1".to_owned()));

        let encrypted = cipher.encrypt_provider_specific_data(&psd).unwrap();
        assert_eq!(encrypted["clientId"], "client-123");
        assert_eq!(encrypted["region"], "us-east-1");
        assert!(
            encrypted["clientSecret"]
                .as_str()
                .unwrap()
                .starts_with(ENVELOPE_PREFIX)
        );

        let decrypted = cipher.decrypt_provider_specific_data(&encrypted).unwrap();
        assert_eq!(decrypted, psd);
    }
}
