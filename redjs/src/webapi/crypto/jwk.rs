use super::registry::*;
use serde::Deserialize;
use zeroize::Zeroizing;

// Borrow the token so escaped key material never enters serde_json's scratch space.
pub(super) fn secret<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Zeroizing<String>>, D::Error> {
    let raw = <&serde_json::value::RawValue>::deserialize(d)?;
    let value = raw
        .get()
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .filter(|s| !s.contains('\\'))
        .ok_or_else(|| serde::de::Error::custom("Expected an unescaped key"))?;
    Ok(Some(Zeroizing::new(value.to_owned())))
}

pub(super) fn encode(data: KeyData) -> Result<Bytes> {
    match data {
        KeyData::Raw(b) => Ok(b),
        KeyData::Jwk(j) => {
            let failed = |_| Error::operation("Cannot encode JWK");
            let mut len = Count(0);
            serde_json::to_writer(&mut len, &j).map_err(failed)?;
            let mut out = Bytes::new(Vec::with_capacity(len.0));
            let capacity = out.capacity();
            serde_json::to_writer(&mut *out, &j).map_err(failed)?;
            // A reallocation would free a copy of the private members without zeroizing it.
            debug_assert_eq!(out.capacity(), capacity);
            Ok(out)
        }
    }
}

struct Count(usize);
impl std::io::Write for Count {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn decode(f: Format, bytes: Bytes) -> Result<KeyData> {
    if f != Format::Jwk {
        return Ok(KeyData::Raw(bytes));
    }
    serde_json::from_slice(&bytes)
        .map(KeyData::Jwk)
        .map_err(|_| Error::data("Invalid wrapped JWK"))
}

#[cfg(test)]
#[test]
fn an_encoded_private_jwk_never_outgrows_its_zeroizing_buffer() {
    let long = |n| Zeroizing::new("A".repeat(n));
    let jwk = Jwk {
        alg: Some("a\"\u{1}lg".into()),
        crv: Some("P-521".into()),
        d: Some(long(88)),
        key_ops: Some(vec!["sign".into(), "verify".into()]),
        kty: Some("EC".into()),
        r#priv: Some(long(4000)),
        r#pub: Some("B".repeat(6000)),
        x: Some("C".repeat(88)),
        y: Some("D".repeat(88)),
        ..Jwk::default()
    };
    let out = encode(KeyData::Jwk(jwk)).unwrap();
    assert_eq!(out.len(), out.capacity());
}
