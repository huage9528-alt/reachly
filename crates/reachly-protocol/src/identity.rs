use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

const DEVICE_ID_BASE: u32 = 100_000_000;
const DEVICE_ID_MODULUS: u32 = 900_000_000;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum IdentityError {
    #[error("device id must be exactly 9 ascii digits")]
    InvalidDeviceId,

    #[error("invalid hmac key: {0}")]
    InvalidKey(String),

    #[error("failed to generate random seed: {0}")]
    Rng(String),
}

/// 9 位数字设备 ID，由公钥指纹派生。
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct DeviceId(String);

impl DeviceId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn parse(value: &str) -> Result<Self, IdentityError> {
        let ok = value.len() == 9 && value.bytes().all(|b| b.is_ascii_digit());
        if ok {
            Ok(Self(value.to_string()))
        } else {
            Err(IdentityError::InvalidDeviceId)
        }
    }
}

impl std::fmt::Display for DeviceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 由公钥派生稳定的 9 位设备 ID：SHA-256 取前 4 字节，映射到 [100000000, 999999999]。
pub fn derive_device_id(public_key: &[u8; 32]) -> DeviceId {
    let digest = Sha256::digest(public_key);
    let raw = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    let value = DEVICE_ID_BASE + (raw % DEVICE_ID_MODULUS);
    DeviceId(format!("{value:09}"))
}

/// 受控端本地身份：Ed25519 密钥对。
#[derive(Clone)]
pub struct DeviceIdentity {
    key: SigningKey,
}

impl DeviceIdentity {
    pub fn generate() -> Result<Self, IdentityError> {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).map_err(|e| IdentityError::Rng(e.to_string()))?;
        Ok(Self::from_seed(seed))
    }

    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            key: SigningKey::from_bytes(&seed),
        }
    }

    /// 私钥导出只用于本机持久化，不过线。
    pub fn to_seed(&self) -> [u8; 32] {
        self.key.to_bytes()
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    pub fn device_id(&self) -> DeviceId {
        derive_device_id(&self.public_key())
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.key.sign(message).to_bytes()
    }

    pub fn verify(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
        let Ok(key) = VerifyingKey::from_bytes(public_key) else {
            return false;
        };
        let sig = Signature::from_bytes(signature);
        key.verify_strict(message, &sig).is_ok()
    }
}

/// 控端持有的密码 → 鉴权证明。
/// proof = HMAC-SHA256(key = password, message = session_id || 0x00 || nonce)
pub fn auth_proof(
    password: &[u8],
    session_id: &str,
    nonce: &[u8],
) -> Result<[u8; 32], IdentityError> {
    let mut mac = HmacSha256::new_from_slice(password)
        .map_err(|e| IdentityError::InvalidKey(e.to_string()))?;
    mac.update(session_id.as_bytes());
    mac.update(&[0u8]);
    mac.update(nonce);
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// 受控端校验鉴权证明，常量时间比较。
pub fn verify_auth_proof(password: &[u8], session_id: &str, nonce: &[u8], proof: &[u8]) -> bool {
    let Ok(expected) = auth_proof(password, session_id, nonce) else {
        return false;
    };
    if proof.len() != expected.len() {
        return false;
    }
    expected.ct_eq(proof).into()
}

#[cfg(test)]
mod tests {
    use super::DeviceIdentity;

    #[test]
    fn the_seed_round_trips_and_keeps_the_device_id() {
        let seed = [7u8; 32];
        let identity = DeviceIdentity::from_seed(seed);
        assert_eq!(identity.to_seed(), seed);
        assert_eq!(
            DeviceIdentity::from_seed(identity.to_seed()).device_id(),
            identity.device_id()
        );
    }
}
