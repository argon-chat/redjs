use super::registry::*;
use sha1::Digest;

pub(super) fn builtins() -> Vec<&'static Algorithm> {
    vec![
        &SHA1,
        &SHA256,
        &SHA384,
        &SHA512,
        #[cfg(feature = "webcrypto")]
        &symmetric::HMAC,
        #[cfg(feature = "webcrypto")]
        &symmetric::PBKDF2,
        #[cfg(feature = "webcrypto")]
        &symmetric::HKDF,
        #[cfg(feature = "webcrypto")]
        &super::cipher::GCM,
        #[cfg(feature = "webcrypto")]
        &super::cipher::CTR,
        #[cfg(feature = "webcrypto")]
        &super::cipher::CBC,
        #[cfg(feature = "webcrypto")]
        &super::cipher::KW,
    ]
}

macro_rules! sha {
    ($id:ident, $name:literal, $hash:ty) => {
        static $id: Algorithm = Algorithm {
            digest: Some(|_, bytes| Ok(Bytes::new(<$hash>::digest(bytes).to_vec()))),
            ..Algorithm::new($name)
        };
    };
}
sha!(SHA1, "SHA-1", sha1::Sha1);
sha!(SHA256, "SHA-256", sha2::Sha256);
sha!(SHA384, "SHA-384", sha2::Sha384);
sha!(SHA512, "SHA-512", sha2::Sha512);

#[cfg(feature = "webcrypto")]
pub(super) mod symmetric {
    use super::*;
    use base64ct::{Base64UrlUnpadded, Encoding};
    use hmac::{KeyInit, Mac};
    use subtle::ConstantTimeEq;
    use zeroize::Zeroizing;

    const HASH: Member = Member("hash", Idl::Hash, true);
    const HMAC_PARAMS: &[Member] = &[HASH, Member("length", Idl::U32, false)];

    pub static HMAC: Algorithm = Algorithm {
        params: &[
            ParamSet(Op::Import, HMAC_PARAMS),
            ParamSet(Op::Generate, HMAC_PARAMS),
            ParamSet(Op::Length, HMAC_PARAMS),
        ],
        generate: Some(generate_hmac),
        import: Some(import_hmac),
        export: Some(export),
        sign: Some(sign),
        verify: Some(|p, k, sig, data| Ok(sign(p, k, data)?.as_slice().ct_eq(sig).into())),
        key_length: Some(|p| match p.number("length") {
            Some(0) => Err(Error::ty("HMAC: length must be positive")),
            n => Ok(Some(n.unwrap_or(block_bits(hash(p)?)))),
        }),
        ..Algorithm::new("HMAC")
    };

    pub static PBKDF2: Algorithm = Algorithm {
        params: &[ParamSet(
            Op::Derive,
            &[
                HASH,
                Member("iterations", Idl::U32, true),
                Member("salt", Idl::Buffer, true),
            ],
        )],
        import: Some(import_base),
        derive_bits: Some(derive),
        key_length: Some(|_| Ok(None)),
        ..Algorithm::new("PBKDF2")
    };
    pub static HKDF: Algorithm = Algorithm {
        params: &[ParamSet(
            Op::Derive,
            &[
                HASH,
                Member("info", Idl::Buffer, true),
                Member("salt", Idl::Buffer, true),
            ],
        )],
        import: Some(import_base),
        derive_bits: Some(derive),
        key_length: Some(|_| Ok(None)),
        ..Algorithm::new("HKDF")
    };

    fn hash(p: &Params) -> Result<&'static str> {
        match p.get("hash") {
            Some(Value::Hash(h @ ("SHA-1" | "SHA-256" | "SHA-384" | "SHA-512"))) => Ok(h),
            _ => Err(Error::unsupported("Unsupported hash")),
        }
    }

    fn block_bits(h: &str) -> u32 {
        if matches!(h, "SHA-384" | "SHA-512") {
            1024
        } else {
            512
        }
    }

    pub(in crate::webapi::crypto) fn allocate(n: usize) -> Result<Bytes> {
        let mut bytes = Bytes::new(Vec::new());
        bytes
            .try_reserve_exact(n)
            .map_err(|_| Error::operation("Result is too large"))?;
        bytes.resize(n, 0);
        Ok(bytes)
    }

    pub(in crate::webapi::crypto) fn generate(
        p: &Params,
        options: Options,
        params: KeyParams,
    ) -> Result<KeyHandle> {
        let bits = params.length.unwrap();
        let mut bytes = allocate(bits.div_ceil(8) as usize)?;
        getrandom::fill(&mut bytes).map_err(|_| Error::operation("Key generation failed"))?;
        secret(p, options, params, bytes)
    }

    pub(in crate::webapi::crypto) fn secret(
        p: &Params,
        options: Options,
        params: KeyParams,
        mut bytes: Bytes,
    ) -> Result<KeyHandle> {
        if let Some(bits) = params.length {
            if bits % 8 != 0 {
                *bytes.last_mut().unwrap() &= 0xff << (8 - bits % 8);
            }
        }
        KeyHandle::new(
            p.algorithm,
            params,
            KeyKind::Secret,
            options,
            Box::new(bytes),
        )
    }

    fn generate_hmac(p: &Params, options: Options) -> Result<KeyHandle> {
        options.usages.only(&["sign", "verify"])?;
        let hash = hash(p)?;
        let length = p.number("length").unwrap_or(block_bits(hash));
        if length == 0 {
            return Err(Error::operation("HMAC: length must be positive"));
        }
        generate(
            p,
            options,
            KeyParams {
                hash: Some(hash),
                length: Some(length),
                ..KeyParams::default()
            },
        )
    }

    fn alg(name: &str, hash: Option<&str>, bits: usize) -> String {
        if let Some(hash) = hash {
            format!("HS{}", hash.trim_start_matches("SHA-"))
        } else {
            format!("A{bits}{}", name.trim_start_matches("AES-"))
        }
    }

    pub(in crate::webapi::crypto) fn decode(
        p: &Params,
        format: Format,
        data: KeyData,
        options: Options,
        hash: Option<&str>,
    ) -> Result<Bytes> {
        let jwk = match (format, data) {
            (Format::Raw | Format::RawSecret, KeyData::Raw(b)) => return Ok(b),
            (Format::Jwk, KeyData::Jwk(j)) => j,
            _ => return Err(Error::unsupported("Unsupported key format")),
        };
        if jwk.kty.as_deref() != Some("oct") {
            return Err(Error::data("JWK kty must be oct"));
        }
        let k = jwk
            .k
            .as_ref()
            .ok_or_else(|| Error::data("JWK k is required"))?;
        let mut bytes = allocate(k.len() * 3 / 4)?;
        Base64UrlUnpadded::decode(k.as_bytes(), &mut bytes)
            .map_err(|_| Error::data("Invalid JWK k"))?;
        if jwk
            .alg
            .is_some_and(|a| a != alg(p.algorithm.name, hash, bytes.len() * 8))
        {
            return Err(Error::data("JWK alg does not match the key"));
        }
        if options.usages != Usages::default()
            && jwk
                .usage
                .is_some_and(|u| u != if hash.is_some() { "sig" } else { "enc" })
        {
            return Err(Error::data("JWK use does not match the key"));
        }
        if let Some(ops) = jwk.key_ops {
            let set: std::collections::HashSet<_> = ops.iter().map(String::as_str).collect();
            if set.len() != ops.len() || !options.usages.names().all(|n| set.contains(n)) {
                return Err(Error::data("Invalid JWK key_ops"));
            }
        }
        if jwk.ext == Some(false) && options.extractable {
            return Err(Error::data("JWK ext forbids extraction"));
        }
        Ok(bytes)
    }

    pub(in crate::webapi::crypto) fn export(key: &KeyHandle, format: Format) -> Result<KeyData> {
        let b = key.material::<Bytes>()?;
        match format {
            Format::Raw | Format::RawSecret => Ok(KeyData::Raw(b.clone())),
            Format::Jwk => Ok(KeyData::Jwk(Jwk {
                kty: Some("oct".into()),
                k: Some(Zeroizing::new(Base64UrlUnpadded::encode_string(b))),
                alg: Some(alg(key.algorithm.name, key.params.hash, b.len() * 8)),
                key_ops: Some(key.options.usages.names().map(str::to_owned).collect()),
                ext: Some(key.options.extractable),
                ..Jwk::default()
            })),
            _ => Err(Error::unsupported("Unsupported key format")),
        }
    }

    fn import_hmac(
        p: &Params,
        format: Format,
        data: KeyData,
        options: Options,
    ) -> Result<KeyHandle> {
        options.usages.only(&["sign", "verify"])?;
        let hash = hash(p)?;
        let b = decode(p, format, data, options, Some(hash))?;
        let bits = u32::try_from(b.len() * 8).map_err(|_| Error::data("HMAC key is too large"))?;
        let n = p.number("length").unwrap_or(bits);
        if bits == 0 || n > bits || bits - n >= 8 {
            return Err(Error::data("Invalid HMAC key length"));
        }
        secret(
            p,
            options,
            KeyParams {
                hash: Some(hash),
                length: Some(n),
                ..KeyParams::default()
            },
            b,
        )
    }

    fn import_base(
        p: &Params,
        format: Format,
        data: KeyData,
        options: Options,
    ) -> Result<KeyHandle> {
        let (Format::Raw | Format::RawSecret, KeyData::Raw(b)) = (format, data) else {
            return Err(Error::unsupported("Derivation requires a raw key"));
        };
        options.usages.only(&["deriveBits", "deriveKey"])?;
        if options.extractable {
            return Err(Error::syntax("Derivation keys cannot be extractable"));
        }
        secret(p, options, KeyParams::default(), b)
    }

    macro_rules! dispatch {
        ($name:expr,$f:ident) => {
            match $name {
                "SHA-1" => $f!(sha1::Sha1),
                "SHA-256" => $f!(sha2::Sha256),
                "SHA-384" => $f!(sha2::Sha384),
                "SHA-512" => $f!(sha2::Sha512),
                _ => return Err(Error::unsupported("Unsupported hash")),
            }
        };
    }

    fn sign(_: &Params, key: &KeyHandle, data: &[u8]) -> Result<Bytes> {
        let secret = key.material::<Bytes>()?;
        macro_rules! mac {
            ($hash:ty) => {{
                let mut mac = hmac::Hmac::<$hash>::new_from_slice(secret)
                    .map_err(|_| Error::operation("HMAC initialization failed"))?;
                mac.update(data);
                Bytes::new(mac.finalize().into_bytes().to_vec())
            }};
        }
        Ok(dispatch!(key.params.hash.unwrap(), mac))
    }

    fn derive(p: &Params, key: &KeyHandle, bits: Option<u32>) -> Result<Bytes> {
        let bits = bits
            .filter(|n| n % 8 == 0)
            .ok_or_else(|| Error::operation("length must be a multiple of eight"))?;
        let size = (bits / 8) as usize;
        let base = key.material::<Bytes>()?;
        let salt = p.buffer("salt");
        macro_rules! kdf {
            ($hash:ty) => {{
                if let Some(iterations) = p.number("iterations") {
                    if iterations == 0 {
                        return Err(Error::operation("PBKDF2: iterations must be positive"));
                    }
                    let mut out = allocate(size)?;
                    if size != 0 {
                        pbkdf2::pbkdf2_hmac::<$hash>(base, salt, iterations, &mut out);
                    }
                    out
                } else {
                    if size > 255 * <$hash as Digest>::output_size() {
                        return Err(Error::operation("HKDF: length exceeds the expansion limit"));
                    }
                    let mut out = allocate(size)?;
                    hkdf::Hkdf::<$hash>::new(Some(salt), base)
                        .expand(p.buffer("info"), &mut out)
                        .map_err(|_| Error::operation("HKDF expansion failed"))?;
                    out
                }
            }};
        }
        Ok(dispatch!(hash(p)?, kdf))
    }
}
