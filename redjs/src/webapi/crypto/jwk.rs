use super::registry::*;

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
