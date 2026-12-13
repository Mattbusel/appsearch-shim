//! Offline license verification (Ed25519). Without a valid license the shim runs
//! in Community mode: at most COMMUNITY_ENGINES engines and COMMUNITY_DOCS documents per engine.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::Value;

const PUBLIC_KEY_B64: &str = "wO1P/irR50pEbyGjQmoYDt0YE/P5v0c40h2TUK3NazE=";
pub const COMMUNITY_ENGINES: usize = 2;
pub const COMMUNITY_DOCS: u64 = 10_000;

#[derive(Clone, Debug)]
pub struct License {
    pub licensee: String,
    pub plan: String,
    pub expires: u64,
}

/// Key format: `ASL1.<base64 payload json>.<base64 signature over payload bytes>`.
pub fn verify(key: &str, now_unix: u64) -> Result<License, String> {
    let parts: Vec<&str> = key.trim().split('.').collect();
    if parts.len() != 3 || parts[0] != "ASL1" {
        return Err("malformed license key".into());
    }
    let payload = STANDARD.decode(parts[1]).map_err(|_| "bad payload encoding")?;
    let sig = STANDARD.decode(parts[2]).map_err(|_| "bad signature encoding")?;
    let pk_bytes: [u8; 32] = STANDARD.decode(PUBLIC_KEY_B64).unwrap().try_into().unwrap();
    let pk = VerifyingKey::from_bytes(&pk_bytes).map_err(|e| e.to_string())?;
    let sig: [u8; 64] = sig.try_into().map_err(|_| "bad signature length")?;
    pk.verify(&payload, &Signature::from_bytes(&sig)).map_err(|_| "license signature invalid")?;
    let v: Value = serde_json::from_slice(&payload).map_err(|_| "bad payload json")?;
    let lic = License {
        licensee: v["licensee"].as_str().unwrap_or("").to_string(),
        plan: v["plan"].as_str().unwrap_or("standard").to_string(),
        expires: v["expires"].as_u64().unwrap_or(0),
    };
    if lic.expires != 0 && lic.expires < now_unix {
        return Err(format!("license expired at {}", lic.expires));
    }
    Ok(lic)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_garbage() {
        assert!(verify("nope", 0).is_err());
        assert!(verify("ASL1.e30=.AAAA", 0).is_err());
    }
}
