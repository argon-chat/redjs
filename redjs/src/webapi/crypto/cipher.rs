use super::{
    algorithms::symmetric::{self, allocate},
    registry::*,
};
use aes::cipher::{
    block_padding::{NoPadding, Pkcs7},
    consts::U16,
    BlockCipherDecrypt, BlockCipherEncrypt, BlockModeDecrypt, BlockModeEncrypt, InnerIvInit,
    KeyInit, StreamCipherCore,
};
use aes_kw::InnerInit;
use ghash::{universal_hash::UniversalHash, Block, GHash};
use subtle::{ConstantTimeEq, ConstantTimeLess};
use zeroize::{Zeroize, Zeroizing};

const LENGTH: &[Member] = &[Member("length", Idl::U16, true)];
const IV: Member = Member("iv", Idl::Buffer, true);

const fn aes(name: &'static str, params: &'static [ParamSet]) -> Algorithm {
    Algorithm {
        params,
        generate: Some(generate),
        import: Some(import),
        export: Some(symmetric::export),
        key_length: Some(length),
        ..Algorithm::new(name)
    }
}

macro_rules! mode {
    ($id:ident,$name:literal,$members:expr) => {
        pub(super) static $id: Algorithm = Algorithm {
            encrypt: Some(encrypt),
            decrypt: Some(decrypt),
            ..aes(
                $name,
                &[
                    ParamSet(Op::Generate, LENGTH),
                    ParamSet(Op::Length, LENGTH),
                    ParamSet(Op::Encrypt, $members),
                    ParamSet(Op::Decrypt, $members),
                ],
            )
        };
    };
}

mode!(
    GCM,
    "AES-GCM",
    &[
        Member("additionalData", Idl::Buffer, false),
        IV,
        Member("tagLength", Idl::U8, false)
    ]
);
mode!(
    CTR,
    "AES-CTR",
    &[
        Member("counter", Idl::Buffer, true),
        Member("length", Idl::U8, true)
    ]
);
mode!(CBC, "AES-CBC", &[IV]);
pub(super) static KW: Algorithm = Algorithm {
    wrap: Some(encrypt),
    unwrap: Some(decrypt),
    ..aes(
        "AES-KW",
        &[ParamSet(Op::Generate, LENGTH), ParamSet(Op::Length, LENGTH)],
    )
};

fn length(p: &Params) -> Result<Option<u32>> {
    match p.number("length") {
        n @ Some(128 | 192 | 256) => Ok(n),
        _ => Err(Error::operation("AES: length must be 128, 192 or 256")),
    }
}
fn validate(p: &Params, opts: Options) -> Result<()> {
    opts.usages.only(if p.algorithm.name == "AES-KW" {
        &["wrapKey", "unwrapKey"]
    } else {
        &["encrypt", "decrypt", "wrapKey", "unwrapKey"]
    })
}
fn generate(p: &Params, opts: Options) -> Result<KeyHandle> {
    validate(p, opts)?;
    symmetric::generate(
        p,
        opts,
        KeyParams {
            hash: None,
            length: length(p)?,
            ..KeyParams::default()
        },
    )
}
fn import(p: &Params, format: Format, data: KeyData, opts: Options) -> Result<KeyHandle> {
    validate(p, opts)?;
    let b = symmetric::decode(p, format, data, opts, None)?;
    if !matches!(b.len(), 16 | 24 | 32) {
        return Err(Error::data("Invalid AES key length"));
    }
    symmetric::secret(
        p,
        opts,
        KeyParams {
            hash: None,
            length: Some(b.len() as u32 * 8),
            ..KeyParams::default()
        },
        b,
    )
}

fn encrypt(p: &Params, k: &KeyHandle, data: &[u8]) -> Result<Bytes> {
    crypt(p, k, data, false)
}
fn decrypt(p: &Params, k: &KeyHandle, data: &[u8]) -> Result<Bytes> {
    crypt(p, k, data, true).map_err(|_| failed())
}
fn failed() -> Error {
    Error::operation("Decryption failed")
}

fn crypt(p: &Params, k: &KeyHandle, data: &[u8], decrypting: bool) -> Result<Bytes> {
    let key = k.material::<Bytes>()?;
    macro_rules! run {
        ($cipher:ty) => {{
            let cipher = <$cipher>::new_from_slice(key).map_err(|_| failed())?;
            match p.algorithm.name {
                "AES-GCM" => gcm(cipher, p, data, decrypting),
                "AES-CTR" => ctr(cipher, p, data),
                "AES-CBC" => cbc(cipher, p, data, decrypting),
                "AES-KW" if decrypting => unwrap(cipher, data),
                "AES-KW" => wrap(cipher, data),
                _ => Err(Error::unsupported("Unsupported AES mode")),
            }
        }};
    }
    match key.len() {
        16 => run!(aes::Aes128),
        24 => run!(aes::Aes192),
        32 => run!(aes::Aes256),
        _ => Err(failed()),
    }
}

fn ctr<C: BlockCipherEncrypt<BlockSize = U16>>(
    cipher: C,
    p: &Params,
    data: &[u8],
) -> Result<Bytes> {
    let counter = u128::from_be_bytes(
        p.buffer("counter")
            .try_into()
            .map_err(|_| Error::operation("AES-CTR: counter must be 16 bytes"))?,
    );
    let Some(bits @ 1..=128) = p.number("length") else {
        return Err(Error::operation("AES-CTR: length must be 1 to 128"));
    };
    let mask = u128::MAX >> (128 - bits);
    let blocks = data.len().div_ceil(16) as u128;
    if blocks.saturating_sub(1) > mask {
        return Err(Error::operation("AES-CTR: counter would repeat"));
    }
    let mut out = Bytes::new(data.to_vec());
    let remaining = mask - (counter & mask);
    let split = if blocks.saturating_sub(1) > remaining {
        (remaining as usize + 1) * 16
    } else {
        data.len()
    };
    let (first, rest) = out.split_at_mut(split);
    type Stream<C> = ctr::CtrCore<C, ctr::flavors::Ctr128BE>;
    Stream::inner_iv_init(&cipher, &counter.to_be_bytes().into())
        .apply_keystream_partial(first.into());
    if !rest.is_empty() {
        Stream::inner_iv_init(&cipher, &(counter & !mask).to_be_bytes().into())
            .apply_keystream_partial(rest.into());
    }
    Ok(out)
}

fn cbc<C: BlockCipherEncrypt<BlockSize = U16> + BlockCipherDecrypt>(
    cipher: C,
    p: &Params,
    data: &[u8],
    decrypting: bool,
) -> Result<Bytes> {
    let iv: &Block = p
        .buffer("iv")
        .try_into()
        .map_err(|_| Error::operation("AES-CBC: iv must be 16 bytes"))?;
    if !decrypting {
        let mut out = allocate(data.len() + 16 - data.len() % 16)?;
        cbc::Encryptor::inner_iv_init(cipher, iv)
            .encrypt_padded_b2b::<Pkcs7>(data, &mut out)
            .map_err(|_| Error::operation("AES-CBC encryption failed"))?;
        return Ok(out);
    }
    if data.is_empty() || data.len() % 16 != 0 {
        return Err(failed());
    }
    let mut out = allocate(data.len())?;
    cbc::Decryptor::inner_iv_init(cipher, iv)
        .decrypt_padded_b2b::<NoPadding>(data, &mut out)
        .map_err(|_| failed())?;
    let n = out[data.len() - 1];
    let mut valid = 0u8.ct_lt(&n) & n.ct_lt(&17);
    for (i, b) in out.iter().rev().take(16).enumerate() {
        valid &= !(i as u8).ct_lt(&n) | b.ct_eq(&n);
    }
    if !bool::from(valid) {
        return Err(failed());
    }
    out.truncate(data.len() - n as usize);
    Ok(out)
}

fn wrap<C: BlockCipherEncrypt<BlockSize = U16>>(cipher: C, data: &[u8]) -> Result<Bytes> {
    if data.len() < 16 || data.len() % 8 != 0 {
        return Err(Error::operation(
            "AES-KW requires at least 16 bytes in 8-byte units",
        ));
    }
    let mut out = allocate(data.len() + 8)?;
    aes_kw::AesKw::inner_init(cipher)
        .wrap_key(data, &mut out)
        .map_err(|_| Error::operation("AES-KW wrapping failed"))?;
    Ok(out)
}

fn unwrap<C: BlockCipherDecrypt<BlockSize = U16>>(cipher: C, data: &[u8]) -> Result<Bytes> {
    if data.len() < 24 || data.len() % 8 != 0 {
        return Err(failed());
    }
    // RFC 3394 §2.2.2, keeping A for a constant-time integrity check.
    let mut out = Bytes::new(data[8..].to_vec());
    let mut block = Zeroizing::new([0u8; 16]);
    block[..8].copy_from_slice(&data[..8]);
    let mut t = (out.len() / 8) as u64 * 6;
    for _ in 0..6 {
        for r in out.chunks_exact_mut(8).rev() {
            for (b, x) in block[..8].iter_mut().zip(t.to_be_bytes()) {
                *b ^= x;
            }
            block[8..].copy_from_slice(r);
            cipher.decrypt_block((&mut *block).into());
            r.copy_from_slice(&block[8..]);
            t -= 1;
        }
    }
    if !bool::from(block[..8].ct_eq(&[0xa6; 8])) {
        return Err(failed());
    }
    Ok(out)
}

fn gcm<C: BlockCipherEncrypt<BlockSize = U16>>(
    cipher: C,
    p: &Params,
    data: &[u8],
    decrypting: bool,
) -> Result<Bytes> {
    let iv = p.buffer("iv");
    let aad = p.buffer("additionalData");
    if iv.is_empty() || iv.len() as u64 > u64::MAX / 8 {
        return Err(Error::operation("AES-GCM: invalid iv length"));
    }
    if aad.len() as u64 > u64::MAX / 8 {
        return Err(Error::operation("AES-GCM: additionalData is too long"));
    }
    let tag_len = match p.number("tagLength").unwrap_or(128) {
        n @ (32 | 64 | 96 | 104 | 112 | 120 | 128) => n as usize / 8,
        _ => return Err(Error::operation("AES-GCM: invalid tagLength")),
    };
    let len = data
        .len()
        .checked_sub(if decrypting { tag_len } else { 0 })
        .ok_or_else(failed)?;
    if len as u64 > (1u64 << 36) - 32 {
        return Err(Error::operation("AES-GCM: data is too long"));
    }
    let mut h = Block::default();
    cipher.encrypt_block(&mut h);
    let hash = GHash::new(&h);
    h.as_mut_slice().zeroize();
    let (stream, mask) = init_ctr(&cipher, &hash, iv);
    if decrypting {
        let (body, tag) = data.split_at(len);
        let expected = compute_tag(hash, mask, aad, body);
        if !bool::from(expected[..tag_len].ct_eq(tag)) {
            return Err(failed());
        }
        let mut out = Bytes::new(body.to_vec());
        stream.apply_keystream_partial(out.as_mut_slice().into());
        Ok(out)
    } else {
        let mut out = allocate(len + tag_len)?;
        let (body, tag) = out.split_at_mut(len);
        body.copy_from_slice(data);
        stream.apply_keystream_partial((&mut *body).into());
        tag.copy_from_slice(&compute_tag(hash, mask, aad, body)[..tag_len]);
        Ok(out)
    }
}

// Adapted from RustCrypto aes-gcm 0.11 (MIT OR Apache-2.0) for runtime IV sizes.
type Ctr32BE<C> = ctr::CtrCore<C, ctr::flavors::Ctr32BE>;
fn init_ctr<'a, C: BlockCipherEncrypt<BlockSize = U16>>(
    cipher: &'a C,
    hash: &GHash,
    nonce: &[u8],
) -> (Ctr32BE<&'a C>, Block) {
    let j0 = if nonce.len() == 12 {
        let mut block = Block::default();
        block[..12].copy_from_slice(nonce);
        block[15] = 1;
        block
    } else {
        let mut ghash = hash.clone();
        ghash.update_padded(nonce);
        let mut block = Block::default();
        let nonce_bits = nonce.len() as u64 * 8;
        block[8..].copy_from_slice(&nonce_bits.to_be_bytes());
        ghash.update(&[block]);
        ghash.finalize()
    };
    let mut ctr = Ctr32BE::inner_iv_init(cipher, &j0);
    let mut mask = Block::default();
    ctr.write_keystream_block(&mut mask);
    (ctr, mask)
}

fn compute_tag(mut ghash: GHash, mask: Block, additional: &[u8], body: &[u8]) -> Block {
    ghash.update_padded(additional);
    ghash.update_padded(body);
    let mut block = Block::default();
    block[..8].copy_from_slice(&(additional.len() as u64 * 8).to_be_bytes());
    block[8..].copy_from_slice(&(body.len() as u64 * 8).to_be_bytes());
    ghash.update(&[block]);
    let mut tag = ghash.finalize();
    for (a, b) in tag.iter_mut().zip(mask.iter()) {
        *a ^= *b;
    }
    tag
}
