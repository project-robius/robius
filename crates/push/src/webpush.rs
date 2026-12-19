//! Web Push message encryption (RFC 8291, with RFC 8188's `aes128gcm`): the keys an instance's
//! endpoint is shared with, and decryption of what's sent to it. Also the random tokens UnifiedPush
//! registrations use.

use std::fmt;

use aes_gcm::{aead::Aead, Aes128Gcm, KeyInit};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hkdf::Hkdf;
use p256::{elliptic_curve::sec1::ToEncodedPoint, PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::{Endpoint, Error, Result};

/// The length of an uncompressed P-256 public key.
const PUBLIC_KEY_LEN: usize = 65;
/// The length of the auth secret.
const AUTH_LEN: usize = 16;
/// The length of an `aes128gcm` header before its key id: salt (16), record size (4), key id length (1).
const HEADER_LEN: usize = 21;
/// The length of the AES-GCM tag that ends every record.
const TAG_LEN: usize = 16;
/// The delimiter that ends the plaintext of a message's last (and, in Web Push, only) record.
const LAST_RECORD_DELIMITER: u8 = 2;

/// An instance's Web Push keys: a P-256 key pair and an auth secret, all base64url without
/// padding. App servers that encrypt use the public key and the auth secret; the private key
/// decrypts what they send.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WebPushKeys {
    /// The private key, 32 bytes.
    private_key: String,
    /// The public key, uncompressed, 65 bytes.
    public_key: String,
    /// The auth secret, 16 bytes.
    auth: String,
}

impl WebPushKeys {
    /// New random keys.
    pub(crate) fn generate() -> Result<Self> {
        let secret = loop {
            let mut bytes = [0; 32];
            fill_random(&mut bytes)?;
            // Fails only for 0 and numbers past the curve's order, a chance of about 2^-32.
            if let Ok(secret) = SecretKey::from_slice(&bytes) {
                break secret;
            }
        };
        let mut auth = [0; AUTH_LEN];
        fill_random(&mut auth)?;
        Ok(Self {
            private_key: encode_base64url(&secret.to_bytes()),
            public_key: encode_base64url(secret.public_key().to_encoded_point(false).as_bytes()),
            auth: encode_base64url(&auth),
        })
    }

    /// The public key, uncompressed, as base64url without padding.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn public_key(&self) -> &str {
        &self.public_key
    }

    /// The auth secret, as base64url without padding.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn auth(&self) -> &str {
        &self.auth
    }

    /// The endpoint at `url` that these keys are for.
    pub(crate) fn build_endpoint(&self, url: String) -> Endpoint {
        Endpoint::WebPush {
            url,
            public_key: self.public_key.clone(),
            auth: self.auth.clone(),
        }
    }

    /// `body` decrypted, if it's a Web Push message encrypted for these keys, else `body` as it
    /// is. Senders that can't encrypt, like Matrix homeservers, send plaintext.
    pub(crate) fn decrypt_or_raw(&self, body: Vec<u8>) -> Vec<u8> {
        self.decrypt(&body).unwrap_or(body)
    }

    /// `body` decrypted, or `None` if it isn't a Web Push message encrypted for these keys.
    pub(crate) fn decrypt(&self, body: &[u8]) -> Option<Vec<u8>> {
        // The header: salt (16), record size (4, big-endian), key id length (1), key id: the
        // sender's public key, uncompressed.
        let header = body.get(..HEADER_LEN)?;
        let (salt, rest) = header.split_at(16);
        let record_size = u32::from_be_bytes(rest[..4].try_into().ok()?);
        if usize::from(rest[4]) != PUBLIC_KEY_LEN {
            return None;
        }
        let sender_key_bytes = body.get(HEADER_LEN..HEADER_LEN + PUBLIC_KEY_LEN)?;
        let record = &body[HEADER_LEN + PUBLIC_KEY_LEN..];
        // Web Push messages are one record, which holds at least the tag and the delimiter and
        // fits the record size. RFC 8188 makes smaller record sizes than 18 invalid.
        if record_size < 18
            || record.len() < TAG_LEN + 1
            || u32::try_from(record.len()).ok()? > record_size
        {
            return None;
        }
        let sender_key = PublicKey::from_sec1_bytes(sender_key_bytes).ok()?;
        let secret = SecretKey::from_slice(&decode_base64url(&self.private_key)?).ok()?;
        let auth = decode_base64url(&self.auth)?;
        let receiver_key = secret.public_key().to_encoded_point(false);

        // RFC 8291 section 3.3: combine the ECDH secret with the auth secret...
        let shared = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), sender_key.as_affine());
        let mut key_info = Vec::with_capacity(14 + 2 * PUBLIC_KEY_LEN);
        key_info.extend_from_slice(b"WebPush: info\0");
        key_info.extend_from_slice(receiver_key.as_bytes());
        key_info.extend_from_slice(sender_key_bytes);
        let mut ikm = [0; 32];
        Hkdf::<Sha256>::new(Some(&auth), shared.raw_secret_bytes())
            .expand(&key_info, &mut ikm)
            .ok()?;
        // ...then RFC 8188 section 2.2 and 2.3: derive the content key and nonce with the salt.
        let hkdf = Hkdf::<Sha256>::new(Some(salt), &ikm);
        let mut key = [0; 16];
        hkdf.expand(b"Content-Encoding: aes128gcm\0", &mut key)
            .ok()?;
        // The first record's nonce is this one, unchanged.
        let mut nonce = [0; 12];
        hkdf.expand(b"Content-Encoding: nonce\0", &mut nonce).ok()?;
        let mut plaintext = Aes128Gcm::new(&key.into())
            .decrypt(&nonce.into(), record)
            .ok()?;

        // The plaintext ends with the delimiter, then any zeros of padding.
        let delimiter = plaintext.iter().rposition(|&byte| byte != 0)?;
        if plaintext[delimiter] != LAST_RECORD_DELIMITER {
            return None;
        }
        plaintext.truncate(delimiter);
        Some(plaintext)
    }
}

impl fmt::Debug for WebPushKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebPushKeys")
            .field("public_key", &self.public_key)
            .finish_non_exhaustive()
    }
}

/// A new random token for a UnifiedPush registration: a version 4 UUID, as UnifiedPush asks.
pub(crate) fn generate_token() -> Result<String> {
    let mut bytes = [0; 16];
    fill_random(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// `bytes` as base64url without padding.
pub(crate) fn encode_base64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The bytes of base64url `text`, with or without padding, or `None` if it isn't base64url.
pub(crate) fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).ok()
}

fn fill_random(bytes: &mut [u8]) -> Result<()> {
    getrandom::getrandom(bytes)
        .map_err(|error| Error::Platform(format!("couldn't get random bytes: {error}")))
}
