//! Lowercase hex text, as Python's `bytes.hex()` and `hexdigest()` write it.

use sha2::{Digest, Sha256};

/// `bytes.hex()`.
#[must_use]
pub(crate) fn encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0xf)]));
    }
    out
}

/// `hashlib.sha256(data).hexdigest()`.
#[must_use]
pub(crate) fn sha256(data: impl AsRef<[u8]>) -> String {
    encode(&Sha256::digest(data))
}

#[cfg(test)]
mod tests {
    #[test]
    fn matches_python() {
        assert_eq!(super::encode(&[0x00, 0x0f, 0xa0, 0xff]), "000fa0ff");
        assert_eq!(super::encode(&[]), "");
        assert_eq!(
            super::sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
