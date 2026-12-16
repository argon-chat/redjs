use std::{any::Any, sync::Arc};
use zeroize::Zeroizing;

pub type Bytes = Zeroizing<Vec<u8>>;
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub struct Error(pub &'static str, pub String);

impl Error {
    pub fn ty(message: impl Into<String>) -> Self {
        Self("TypeError", message.into())
    }
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self("NotSupportedError", message.into())
    }
    pub fn syntax(message: impl Into<String>) -> Self {
        Self("SyntaxError", message.into())
    }
    pub fn data(message: impl Into<String>) -> Self {
        Self("DataError", message.into())
    }
    pub fn operation(message: impl Into<String>) -> Self {
        Self("OperationError", message.into())
    }
    pub fn access(message: impl Into<String>) -> Self {
        Self("InvalidAccessError", message.into())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    Digest,
    Generate,
    Import,
    Export,
    Sign,
    Verify,
    Derive,
    Length,
    Encrypt,
    Decrypt,
    Wrap,
    Unwrap,
    Encapsulate,
    Decapsulate,
}

#[derive(Clone, Copy)]
pub enum Idl {
    Hash,
    Buffer,
    U8,
    U16,
    U32,
    String,
    Key,
}

pub struct Member(pub &'static str, pub Idl, pub bool);
pub struct ParamSet(pub Op, pub &'static [Member]);

pub enum Value {
    Hash(&'static str),
    Buffer(Bytes),
    Number(u32),
    String(String),
    Key(KeyHandle),
}

pub struct Params {
    pub algorithm: &'static Algorithm,
    pub fields: Vec<(&'static str, Value)>,
}

impl Params {
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.fields.iter().find(|f| f.0 == name).map(|f| &f.1)
    }
    pub fn number(&self, name: &str) -> Option<u32> {
        match self.get(name) {
            Some(Value::Number(n)) => Some(*n),
            _ => None,
        }
    }
    pub fn buffer(&self, name: &str) -> &[u8] {
        match self.get(name) {
            Some(Value::Buffer(v)) => v,
            _ => &[],
        }
    }
    pub fn string(&self, name: &str) -> Option<&str> {
        match self.get(name) {
            Some(Value::String(s)) => Some(s),
            _ => None,
        }
    }
    pub fn key(&self, name: &str) -> Option<&KeyHandle> {
        match self.get(name) {
            Some(Value::Key(k)) => Some(k),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Raw,
    Jwk,
    Spki,
    Pkcs8,
    RawPublic,
    RawPrivate,
    RawSeed,
    RawSecret,
}

#[derive(Default)]
#[cfg_attr(feature = "webcrypto", derive(serde::Serialize, serde::Deserialize))]
pub struct Jwk {
    #[cfg_attr(feature = "webcrypto", serde(skip_serializing_if = "Option::is_none"))]
    pub alg: Option<String>,
    #[cfg_attr(feature = "webcrypto", serde(skip_serializing_if = "Option::is_none"))]
    pub crv: Option<String>,
    #[cfg_attr(
        feature = "webcrypto",
        serde(
            default,
            deserialize_with = "super::jwk::secret",
            skip_serializing_if = "Option::is_none"
        )
    )]
    pub d: Option<Zeroizing<String>>,
    #[cfg_attr(feature = "webcrypto", serde(skip_serializing_if = "Option::is_none"))]
    pub ext: Option<bool>,
    #[cfg_attr(
        feature = "webcrypto",
        serde(
            default,
            deserialize_with = "super::jwk::secret",
            skip_serializing_if = "Option::is_none"
        )
    )]
    pub k: Option<Zeroizing<String>>,
    #[cfg_attr(feature = "webcrypto", serde(skip_serializing_if = "Option::is_none"))]
    pub key_ops: Option<Vec<String>>,
    #[cfg_attr(feature = "webcrypto", serde(skip_serializing_if = "Option::is_none"))]
    pub kty: Option<String>,
    #[cfg_attr(
        feature = "webcrypto",
        serde(
            default,
            deserialize_with = "super::jwk::secret",
            skip_serializing_if = "Option::is_none"
        )
    )]
    pub r#priv: Option<Zeroizing<String>>,
    #[cfg_attr(feature = "webcrypto", serde(skip_serializing_if = "Option::is_none"))]
    pub r#pub: Option<String>,
    #[cfg_attr(
        feature = "webcrypto",
        serde(skip_serializing_if = "Option::is_none", rename = "use")
    )]
    pub usage: Option<String>,
    #[cfg_attr(feature = "webcrypto", serde(skip_serializing_if = "Option::is_none"))]
    pub x: Option<String>,
    #[cfg_attr(feature = "webcrypto", serde(skip_serializing_if = "Option::is_none"))]
    pub y: Option<String>,
}

pub enum KeyData {
    Raw(Bytes),
    Jwk(Jwk),
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Usages(u16);

impl Usages {
    pub const NAMES: [&'static str; 12] = [
        "encrypt",
        "decrypt",
        "sign",
        "verify",
        "deriveKey",
        "deriveBits",
        "wrapKey",
        "unwrapKey",
        "encapsulateKey",
        "encapsulateBits",
        "decapsulateKey",
        "decapsulateBits",
    ];
    pub fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        let mut set = Self::default();
        for name in names {
            set.insert(name)?;
        }
        Ok(set)
    }
    pub(super) fn insert(&mut self, name: &str) -> Result<()> {
        let Some(i) = Self::NAMES.iter().position(|v| *v == name) else {
            return Err(Error::ty("Unknown key usage"));
        };
        self.0 |= 1 << i;
        Ok(())
    }
    pub fn names(self) -> impl Iterator<Item = &'static str> {
        Self::NAMES
            .into_iter()
            .enumerate()
            .filter_map(move |(i, name)| (self.0 & (1 << i) != 0).then_some(name))
    }
    pub fn only(self, allowed: &[&str]) -> Result<()> {
        if self.names().any(|name| !allowed.contains(&name)) {
            return Err(Error::syntax(
                "Key usage is not permitted for this algorithm",
            ));
        }
        Ok(())
    }
    pub fn intersection(self, names: &[&str]) -> Self {
        Self(
            self.0
                & Self::NAMES
                    .iter()
                    .enumerate()
                    .filter(|(_, n)| names.contains(n))
                    .fold(0, |m, (i, _)| m | 1 << i),
        )
    }
    pub fn contains(self, name: &str) -> bool {
        self.names().any(|n| n == name)
    }
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    pub usages: Usages,
    pub extractable: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyParams {
    pub hash: Option<&'static str>,
    pub length: Option<u32>,
    pub named_curve: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    Secret,
    Public,
    Private,
}

impl KeyKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Secret => "secret",
            Self::Public => "public",
            Self::Private => "private",
        }
    }
}

pub trait KeyMaterial: Any + Send + Sync {}
impl KeyMaterial for Bytes {}

pub struct KeyInner {
    pub algorithm: &'static Algorithm,
    pub params: KeyParams,
    pub kind: KeyKind,
    pub options: Options,
    material: Box<dyn KeyMaterial>,
}

#[derive(Clone)]
pub struct KeyHandle(Arc<KeyInner>);
impl std::ops::Deref for KeyHandle {
    type Target = KeyInner;
    fn deref(&self) -> &KeyInner {
        &self.0
    }
}
impl std::fmt::Debug for KeyHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut alg = self.algorithm.name.to_string();
        if let Some(hash) = self.params.hash {
            alg.push_str(&format!(", hash: {hash}"));
        }
        if let Some(length) = self.params.length {
            alg.push_str(&format!(", length: {length}"));
        }
        if let Some(curve) = self.params.named_curve {
            alg.push_str(&format!(", namedCurve: {curve}"));
        }
        write!(
            f,
            "CryptoKey {{ type: {}, algorithm: {{ name: {} }}, extractable: {}, usages: {:?} }}",
            self.kind.name(),
            alg,
            self.options.extractable,
            self.options.usages.names().collect::<Vec<_>>()
        )
    }
}
impl KeyHandle {
    pub fn new(
        algorithm: &'static Algorithm,
        params: KeyParams,
        kind: KeyKind,
        options: Options,
        material: Box<dyn KeyMaterial>,
    ) -> Result<Self> {
        if kind != KeyKind::Public && options.usages == Usages::default() {
            return Err(Error::syntax(
                "A secret or private key requires at least one usage",
            ));
        }
        Ok(Self(Arc::new(KeyInner {
            algorithm,
            params,
            kind,
            options,
            material,
        })))
    }
    pub fn material<T: KeyMaterial>(&self) -> Result<&T> {
        (&*self.material as &dyn Any)
            .downcast_ref()
            .ok_or_else(|| Error::access("Wrong key material"))
    }
    pub(super) fn check(&self, p: &Params, usage: &str) -> Result<()> {
        if !std::ptr::eq(self.algorithm, p.algorithm)
            || !self.options.usages.names().any(|n| n == usage)
        {
            return Err(Error::access(format!("Key cannot be used for {usage}")));
        }
        Ok(())
    }
}

pub struct KeyPair {
    pub public: KeyHandle,
    pub private: KeyHandle,
}

pub struct Encapsulated {
    pub shared_key: Bytes,
    pub ciphertext: Bytes,
}

pub type GenerateFn = fn(&Params, Options) -> Result<KeyHandle>;
pub type GeneratePairFn = fn(&Params, Options) -> Result<KeyPair>;
pub type ImportFn = fn(&Params, Format, KeyData, Options) -> Result<KeyHandle>;
pub type ExportFn = fn(&KeyHandle, Format) -> Result<KeyData>;
pub type CipherFn = fn(&Params, &KeyHandle, &[u8]) -> Result<Bytes>;
pub type VerifyFn = fn(&Params, &KeyHandle, &[u8], &[u8]) -> Result<bool>;
pub type EncapsulateFn = fn(&Params, &KeyHandle) -> Result<Encapsulated>;
pub type DeriveFn = fn(&Params, &KeyHandle, Option<u32>) -> Result<Bytes>;
pub type KeyLengthFn = fn(&Params) -> Result<Option<u32>>;
pub type DigestFn = fn(&Params, &[u8]) -> Result<Bytes>;
/// The advisory for keys with these parameters, said once per process.
pub type AdvisoryFn = fn(&KeyParams) -> Option<&'static str>;

pub struct Algorithm {
    pub name: &'static str,
    pub params: &'static [ParamSet],
    pub generate: Option<GenerateFn>,
    pub generate_pair: Option<GeneratePairFn>,
    pub import: Option<ImportFn>,
    pub export: Option<ExportFn>,
    pub sign: Option<CipherFn>,
    pub verify: Option<VerifyFn>,
    pub derive_bits: Option<DeriveFn>,
    pub key_length: Option<KeyLengthFn>,
    pub digest: Option<DigestFn>,
    pub encrypt: Option<CipherFn>,
    pub decrypt: Option<CipherFn>,
    pub wrap: Option<CipherFn>,
    pub unwrap: Option<CipherFn>,
    pub encapsulate: Option<EncapsulateFn>,
    pub decapsulate: Option<CipherFn>,
    pub advisory: Option<AdvisoryFn>,
}

impl Algorithm {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            params: &[],
            generate: None,
            generate_pair: None,
            import: None,
            export: None,
            sign: None,
            verify: None,
            derive_bits: None,
            key_length: None,
            digest: None,
            encrypt: None,
            decrypt: None,
            wrap: None,
            unwrap: None,
            encapsulate: None,
            decapsulate: None,
            advisory: None,
        }
    }
    pub fn supports(&self, op: Op) -> bool {
        match op {
            Op::Digest => self.digest.is_some(),
            Op::Generate => self.generate.is_some() || self.generate_pair.is_some(),
            Op::Import => self.import.is_some(),
            Op::Export => self.export.is_some(),
            Op::Sign => self.sign.is_some(),
            Op::Verify => self.verify.is_some(),
            Op::Derive => self.derive_bits.is_some(),
            Op::Length => self.key_length.is_some(),
            Op::Encrypt => self.encrypt.is_some(),
            Op::Decrypt => self.decrypt.is_some(),
            Op::Wrap => self.wrap.is_some(),
            Op::Unwrap => self.unwrap.is_some(),
            Op::Encapsulate => self.encapsulate.is_some(),
            Op::Decapsulate => self.decapsulate.is_some(),
        }
    }
}

#[derive(Clone)]
pub struct Registry(Arc<Vec<&'static Algorithm>>);
impl Default for Registry {
    fn default() -> Self {
        Self(Arc::new(super::algorithms::builtins()))
    }
}
impl Registry {
    pub fn register(&mut self, algorithm: &'static Algorithm) {
        let rows = Arc::make_mut(&mut self.0);
        rows.retain(|a| !a.name.eq_ignore_ascii_case(algorithm.name));
        rows.push(algorithm);
    }
    pub fn algorithms(&self) -> &[&'static Algorithm] {
        &self.0
    }
    pub fn lookup(&self, name: &str, op: Op) -> Result<&'static Algorithm> {
        self.0
            .iter()
            .copied()
            .find(|a| a.name.eq_ignore_ascii_case(name) && a.supports(op))
            .ok_or_else(|| Error::unsupported(format!("Unsupported algorithm for {op:?}")))
    }
}
