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
            let mut out = Bytes::new(Vec::with_capacity(
                j.k.as_ref().map_or(0, |s| s.len()) + 256,
            ));
            serde_json::to_writer(&mut *out, &j)
                .map_err(|_| Error::operation("Cannot encode JWK"))?;
            Ok(out)
        }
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
