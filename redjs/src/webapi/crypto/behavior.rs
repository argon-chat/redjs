use super::registry::*;
use crate::{
    api::Context,
    webapi::testing::{ctx, s},
};
use std::time::{Duration, Instant};

fn hex(text: &str) -> Bytes {
    Bytes::new(
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect(),
    )
}

#[test]
fn published_mac_and_derivation_vectors() {
    let registry = Registry::default();
    for line in include_str!("../../../testdata/crypto/mac-kdf.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
    {
        let v: Vec<_> = line.split('|').collect();
        let name = v[3];
        let expected = v[2] == "valid";
        let a = registry.lookup(name, Op::Import).unwrap();
        let h = registry.lookup(v[4], Op::Digest).unwrap().name;
        let mut p = Params {
            algorithm: a,
            fields: vec![("hash", Value::Hash(h))],
        };
        let usage = if name == "HMAC" {
            "verify"
        } else {
            "deriveBits"
        };
        let opts = Options {
            extractable: false,
            usages: Usages::from_names([usage]).unwrap(),
        };
        let k = a.import.unwrap()(&p, Format::Raw, KeyData::Raw(hex(v[5])), opts).unwrap();
        if name == "HMAC" {
            if v[2] == "prefix" {
                let mac = a.sign.unwrap()(&p, &k, &hex(v[6])).unwrap();
                assert!(mac.starts_with(&hex(v[7])));
            }
            let actual = a.verify.unwrap()(&p, &k, &hex(v[7]), &hex(v[6])).unwrap();
            assert_eq!(actual, expected, "{} {}", v[0], v[1]);
        } else {
            p.fields.push(("salt", Value::Buffer(hex(v[6]))));
            p.fields.push(if name == "PBKDF2" {
                ("iterations", Value::Number(v[7].parse().unwrap()))
            } else {
                ("info", Value::Buffer(hex(v[7])))
            });
            let out = a.derive_bits.unwrap()(&p, &k, Some(v[8].parse::<u32>().unwrap() * 8));
            if expected {
                assert_eq!(
                    out.unwrap().as_slice(),
                    hex(v[9]).as_slice(),
                    "{} {}",
                    v[0],
                    v[1]
                );
            } else {
                assert!(out.is_err(), "{} {}", v[0], v[1]);
            }
        }
    }
}

fn pump(c: &Context) {
    // SAFETY: match the worker loop's VM lock around the pump.
    unsafe {
        crate::ffi::redjs_lock(c.raw());
        crate::ffi::redjs_pump(c.raw(), 7, &mut Default::default());
        crate::ffi::redjs_unlock(c.raw());
    }
}

fn run(c: &Context, body: &str) {
    let src = format!(
        r#"globalThis.testResult = null;
    (async () => {{
      const subtle=crypto.subtle, bytes=(...args)=>new Uint8Array(args);
      const eq=(a,b)=>{{ if (JSON.stringify(a)!==JSON.stringify(b)) throw Error(JSON.stringify([a,b])); }};
      const rejects=async(p,name)=>{{try{{await p;}}catch(e){{eq(e.name,name);return;}}throw Error("expected "+name);}};
      const hex=b=>Array.from(new Uint8Array(b),v=>v.toString(16).padStart(2,'0')).join('');
      {body}
    }})().then(()=>testResult="pass", e=>testResult=String(e)+" "+e.stack);0"#
    );
    s(c, &src);
    let start = Instant::now();
    loop {
        pump(c);
        let result = s(c, "testResult");
        if result != "null" {
            assert_eq!(result, "pass");
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "promise did not settle"
        );
        std::thread::yield_now();
    }
}

#[test]
fn key_brand_clone_usages_and_jwk() {
    let c = ctx();
    run(
        &c,
        r#"
      const alg={name:"hMac",hash:"sha-256"};
      for (const create of [()=>CryptoKey(),()=>new CryptoKey()]) {
        try {create();throw Error("constructor");}catch(e){eq(e.name,"TypeError")}
      }
      const k=await subtle.importKey("raw",bytes(1,2,3),alg,true,["sign","verify"]);
      eq(k instanceof CryptoKey,true);eq(k.type,"secret");
      eq(k.algorithm.name,"HMAC");eq(k.algorithm.hash.name,"SHA-256");eq(k.algorithm.length,24);
      eq(k.usages,["sign","verify"]);eq(k.algorithm===k.algorithm && k.usages===k.usages,true);
      for(const o of [k.algorithm,k.algorithm.hash,k.usages]) eq(Object.isFrozen(o),true);
      const jwk=await subtle.exportKey("jwk",k);
      eq(jwk,{alg:"HS256",ext:true,k:"AQID",key_ops:["sign","verify"],kty:"oct"});
      await rejects(subtle.importKey("jwk",undefined,alg,true,["sign"]),"DataError");
      const imported=await subtle.importKey("jwk",{...jwk,use:"sig"},alg,false,["verify"]);
      await rejects(subtle.exportKey("raw",imported),"InvalidAccessError");
      await rejects(subtle.sign("HMAC",imported,bytes()),"InvalidAccessError");
      for(const bad of [{kty:"RSA"},{k:undefined},{k:"AQID="},{k:"A+"},{alg:"HS512"},{use:"enc"},
                         {key_ops:["sign","sign"]},{key_ops:["verify"]},{ext:false}]) {
        await rejects(subtle.importKey("jwk",{...jwk,...bad},alg,true,["sign"]),"DataError");
      }
      for(const length of [0,16,25]) await rejects(subtle.importKey("raw",bytes(1,2,3),{...alg,length},true,["sign"]),"DataError");
      const clone=structuredClone([k,k]);
      eq(clone[0]===clone[1] && clone[0]!==k,true);
      const sig=await subtle.sign("HMAC",clone[0],bytes(4));
      eq(await subtle.verify("HMAC",imported,sig,bytes(4)),true);
      new Uint8Array(sig)[0]^=1; eq(await subtle.verify("HMAC",imported,sig,bytes(4)),false);
      try {structuredClone(k,{transfer:[k]});throw Error("transfer");} catch(e){eq(e.name,"DataCloneError")}
      globalThis.isolateKey=k;
    "#,
    );
    let key = c.global_get("isolateKey").unwrap();
    // SAFETY: the global keeps the wrapper alive during serialization.
    unsafe {
        assert!(
            crate::webapi::serialize::serialize_isolate(c.raw(), key.0, &[], &mut |_| true)
                .is_err()
        );
    }
}

#[test]
fn normalizes_before_copying_and_preserves_getter_errors() {
    run(
        &ctx(),
        r#"
      const a=bytes(1,2,3);
      const hash=await subtle.digest("SHA-256",a);
      eq(hex(await subtle.digest({get name(){a.fill(9);return "SHA-256"}},a)),hex(await subtle.digest("SHA-256",bytes(9,9,9))));
      for(const id of [null,42]) await rejects(subtle.digest(id,a),"NotSupportedError");
      eq(hex(await subtle.digest({name:new String("SHA-256")},bytes(1,2,3))),hex(hash));
      const alg={name:"HMAC",hash:{name:{toString(){return "SHA-256"}}}};
      const key=await subtle.generateKey(alg,false,["verify"]);
      eq(key.algorithm.hash.name,"SHA-256");
      function* invalid(){yield "invalid";throw Error("advanced after failure")}
      await rejects(subtle.generateKey(alg,false,invalid()),"TypeError");
      await rejects(subtle.digest(" SHA-256",a),"NotSupportedError");
      const error={};
      try {await subtle.digest({get name(){throw error}},a);throw Error("getter")}catch(e){eq(e===error,true)}
      const noRead={get name(){throw Error("read early")}};
      await rejects(subtle.importKey("raw",{},"NOPE",true,["sign"]),"NotSupportedError");
      const data=bytes(1);
      const h=await subtle.importKey("raw",data,{get name(){data[0]=2;return "HMAC"},hash:"SHA-256"},true,["sign","verify"]);
      eq(hex(await subtle.exportKey("raw",h)),"02");
      const sig=await subtle.sign({get name(){data[0]=3;return "HMAC"}},h,data);
      data[0]=4;
      eq(await subtle.verify({get name(){data[0]=3;return "HMAC"}},h,sig,data),true);
      if(typeof SharedArrayBuffer!=="undefined"){
        const shared=new SharedArrayBuffer(4);
        for(const v of [shared,new DataView(shared),new Uint8Array(shared)]){
          await rejects(subtle.digest(noRead,v),"TypeError");
          await rejects(subtle.importKey("raw",v,noRead,true,["sign"]),"TypeError");
        }
      }
    "#,
    );
}

#[test]
fn aes_keys_and_wrapping() {
    run(
        &ctx(),
        r#"
      const base=await subtle.importKey("raw",bytes(8),"HKDF",false,["deriveKey"]);
      const source={name:"HKDF",hash:"SHA-256",info:bytes(2),salt:bytes(3)};
      for(const name of ["AES-GCM","AES-CTR","AES-CBC","AES-KW"]){
        for(const length of [128,192,256]) {
          const key=await subtle.deriveKey(source,base,{name,length},true,["wrapKey"]);
          const j=await subtle.exportKey("jwk",key);
          eq(j.alg,"A"+length+name.slice(4));
          const copy=await subtle.importKey("jwk",{...j,use:"enc"},name,true,["wrapKey"]);
          eq(hex(await subtle.exportKey("raw",copy)),hex(await subtle.exportKey("raw",key)));
          for(const bad of [{alg:"HS256"},{use:"sig"},{ext:false},{k:"AAAA"},{key_ops:[]}]){
            await rejects(subtle.importKey("jwk",{...j,...bad},name,true,["wrapKey"]),"DataError");
          }
        }
        await rejects(subtle.generateKey({name,length:129},true,["wrapKey"]),"OperationError");
      }
      const secret=await subtle.generateKey({name:"AES-CBC",length:128},true,["decrypt"]);
      const hidden=await subtle.generateKey({name:"AES-CBC",length:128},false,["decrypt"]);
      const short=await subtle.importKey("raw",new Uint8Array(8),{name:"HMAC",hash:"SHA-256"},true,["sign"]);
      for(const name of ["AES-KW","AES-GCM"]){
        const p={name,iv:new Uint8Array(12)};
        const key=await subtle.generateKey({name,length:256},false,["wrapKey","unwrapKey"]);
        await rejects(subtle.wrapKey("raw",hidden,key,p),"InvalidAccessError");
        await rejects(subtle.wrapKey("raw",base,key,p),"NotSupportedError");
        const other=await subtle.generateKey({name,length:128},true,["unwrapKey"]);
        await rejects(subtle.wrapKey("raw",base,other,p),"InvalidAccessError");
        for(const f of ["raw","jwk"]){
          if(name==="AES-KW" && f==="jwk"){
            await rejects(subtle.wrapKey(f,short,key,p),"OperationError");
            continue;
          }
          const ct=await subtle.wrapKey(f,secret,key,p);
          const unwrap=(data,usages)=>subtle.unwrapKey(f,data,key,p,"AES-CBC",true,usages);
          const got=await unwrap(ct,["decrypt"]);
          eq(hex(await subtle.exportKey("raw",got)),hex(await subtle.exportKey("raw",secret)));
          await rejects(unwrap(ct,[]),"SyntaxError");
          const corrupted=ct.slice(0);
          const target={get name(){new Uint8Array(corrupted).fill(0);return "AES-CBC"}};
          await rejects(subtle.unwrapKey(f,corrupted,key,p,target,true,["decrypt"]),"OperationError");
          new Uint8Array(ct)[0]^=1;
          await rejects(unwrap(ct,[]),"OperationError");
        }
        if(name==="AES-KW"){
          await rejects(subtle.wrapKey("raw",short,key,p),"OperationError");
          await rejects(subtle.unwrapKey("raw",new Uint8Array(16),key,p,"AES-GCM",true,["encrypt"]),"OperationError");
        }
      }
    "#,
    );
}

#[test]
fn cipher_failures_and_counter_wrap() {
    run(
        &ctx(),
        r#"
      for(const name of ["AES-GCM","AES-CBC","AES-CTR"]){
        const key=await subtle.generateKey({name,length:128},false,["encrypt","decrypt"]);
        const iv=new Uint8Array(16), data=new Uint8Array(16);
        const p={name,iv,counter:iv,length:8};
        const ct=await subtle.encrypt(p,key,data);
        eq(hex(await subtle.encrypt({...p,get name(){data.fill(1);return name}},key,data)),hex(await subtle.encrypt(p,key,new Uint8Array(16).fill(1))));
        eq(hex(await subtle.decrypt(p,key,ct)),"00".repeat(16));
        if(typeof SharedArrayBuffer!=="undefined"){
          const shared=new Uint8Array(new SharedArrayBuffer(16));
          await rejects(subtle.encrypt({...p,iv:shared,counter:shared},key,data),"TypeError");
          await rejects(subtle.decrypt(p,key,shared),"TypeError");
        }
        if(name==="AES-GCM"){
          await rejects(subtle.decrypt(p,key,bytes(1)),"OperationError");
          await rejects(subtle.encrypt({...p,tagLength:72},key,data),"OperationError");
          await rejects(subtle.encrypt({...p,iv:bytes()},key,data),"OperationError");
          new Uint8Array(ct)[31]^=1;
          await rejects(subtle.decrypt(p,key,ct),"OperationError");
        }else if(name==="AES-CBC"){
          new Uint8Array(ct)[15]^=16;
          await rejects(subtle.decrypt(p,key,ct),"OperationError");
        }else{
          for(const length of [1,33,64,127,128]){
            const counter=new Uint8Array(16).fill(255);
            const first=await subtle.encrypt({...p,counter},key,data);
            const wrapped=await subtle.encrypt({name,length,counter},key,new Uint8Array(32).fill(1));
            for(let i=0;i<length;i++)counter[15-(i>>3)]&=~(1<<(i%8));
            const second=await subtle.encrypt({...p,counter},key,data);
            eq(hex(wrapped),hex(first)+hex(second));
          }
          await rejects(subtle.encrypt({...p,length:1},key,new Uint8Array(33)),"OperationError");
        }
      }
    "#,
    );
}

#[cfg(feature = "workers")]
#[test]
fn large_encrypts_share_a_pump() {
    let c = ctx();
    run(
        &c,
        r#"globalThis.testKey=await subtle.generateKey({name:"AES-GCM",length:128},false,["encrypt"])"#,
    );
    s(
        &c,
        r#"globalThis.completed=0;
        for(let i=0;i<40;i++)crypto.subtle.encrypt({name:"AES-GCM",iv:new Uint8Array([i])},testKey,new Uint8Array(65537)).then(()=>completed++);0"#,
    );
    let start = Instant::now();
    while crate::webapi::jobs::queued(c.raw()) < 40 {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::yield_now();
    }
    crate::web::set_thread_pump_budget_us(Some(0));
    pump(&c);
    crate::web::set_thread_pump_budget_us(None);
    assert_eq!(s(&c, "completed"), "40");
}

#[test]
fn published_aes_vectors() {
    let registry = Registry::default();
    for line in include_str!("../../../testdata/crypto/aes.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
    {
        let v: Vec<_> = line.split('|').collect();
        let a = registry
            .lookup(&format!("AES-{}", v[2]), Op::Import)
            .unwrap();
        let mut p = Params {
            algorithm: a,
            fields: vec![
                ("iv", Value::Buffer(hex(v[5]))),
                ("additionalData", Value::Buffer(hex(v[6]))),
            ],
        };
        if v[2] == "GCM" {
            p.fields
                .push(("tagLength", Value::Number(v[9].len() as u32 * 4)));
        }
        if v[2] == "CTR" {
            p.fields.push(("counter", Value::Buffer(hex(v[5]))));
            p.fields.push(("length", Value::Number(128)));
        }
        let opts = Options {
            extractable: false,
            usages: Usages::from_names(["wrapKey", "unwrapKey"]).unwrap(),
        };
        let k = a.import.unwrap()(&p, Format::Raw, KeyData::Raw(hex(v[4])), opts).unwrap();
        let msg = hex(v[7]);
        let ct = hex(&format!("{}{}", v[8], v[9]));
        let enc = a.encrypt.or(a.wrap).unwrap();
        let dec = a.decrypt.or(a.unwrap).unwrap();
        if v[3] == "valid" {
            let got = enc(&p, &k, &msg).unwrap_or_else(|e| panic!("{} {} {e:?}", v[0], v[1]));
            if v[0] == "SP800-38A" && v[2] == "CBC" {
                assert_eq!(&got[..ct.len()], ct.as_slice());
                continue;
            }
            assert_eq!(got, ct, "{} {}", v[0], v[1]);
            assert_eq!(dec(&p, &k, &ct).unwrap(), msg, "{} {}", v[0], v[1]);
        } else {
            assert!(dec(&p, &k, &ct).is_err(), "{} {}", v[0], v[1]);
        }
    }
}

#[test]
fn wrapped_jwk_rejects_escapes_only_in_key_material() {
    let decode = |s: &str| super::jwk::decode(Format::Jwk, Bytes::new(s.as_bytes().to_vec()));
    assert!(decode(r#"{"kty":"o\u0063t","k":"AQID"}"#).is_ok());
    assert!(decode(r#"{"kty":"oct","\u006b":"A\u0051ID"}"#).is_err());
}

#[test]
fn gcm_crosses_the_low_counter_boundary() {
    use aes::cipher::{consts::U16, BlockCipherEncrypt, KeyInit};
    use aes_gcm::{aead::AeadInOut, AesGcm};
    use ghash::{universal_hash::UniversalHash, Block, GHash};

    let vector = include_str!("../../../testdata/crypto/aes.txt")
        .lines()
        .find(|l| l.starts_with("aes_gcm|83|"))
        .unwrap()
        .split('|')
        .collect::<Vec<_>>();
    let raw = hex(vector[4]);
    let iv = hex(vector[5]);
    let msg = hex(vector[7]);
    let mut h = Block::default();
    aes::Aes128::new_from_slice(&raw)
        .unwrap()
        .encrypt_block(&mut h);
    let mut hash = GHash::new(&h);
    hash.update_padded(&iv);
    hash.update(&[(iv.len() as u128 * 8).to_be_bytes().into()]);
    assert_eq!(&hash.finalize()[12..], &0xffff_fffe_u32.to_be_bytes());
    assert!(msg.len() > 16);

    let mut reference = msg.clone();
    let tag = AesGcm::<aes::Aes128, U16>::new_from_slice(&raw)
        .unwrap()
        .encrypt_inout_detached(
            iv.as_slice().try_into().unwrap(),
            &[],
            reference.as_mut_slice().into(),
        )
        .unwrap();
    reference.extend_from_slice(&tag);
    let a = &super::cipher::GCM;
    let p = Params {
        algorithm: a,
        fields: vec![("iv", Value::Buffer(iv))],
    };
    let opts = Options {
        extractable: false,
        usages: Usages::from_names(["encrypt", "decrypt"]).unwrap(),
    };
    let key = a.import.unwrap()(&p, Format::Raw, KeyData::Raw(raw), opts).unwrap();
    assert_eq!(a.encrypt.unwrap()(&p, &key, &msg).unwrap(), reference);
    assert_eq!(a.decrypt.unwrap()(&p, &key, &reference).unwrap(), msg);
}

#[test]
fn gcm_matches_rustcrypto_for_every_tag_size() {
    use aes::cipher::{consts::*, KeyInit};
    use aes_gcm::{aead::AeadInOut, AesGcm};
    let a = &super::cipher::GCM;
    let mut p = Params {
        algorithm: a,
        fields: vec![
            ("iv", Value::Buffer(Bytes::new(vec![8; 12]))),
            ("additionalData", Value::Buffer(hex("010203"))),
        ],
    };
    let opts = Options {
        extractable: false,
        usages: Usages::from_names(["encrypt"]).unwrap(),
    };
    let raw = [7; 24];
    let key = a.import.unwrap()(
        &p,
        Format::Raw,
        KeyData::Raw(Bytes::new(raw.to_vec())),
        opts,
    )
    .unwrap();
    macro_rules! compare {
        ($size:ty) => {{
            let cipher = AesGcm::<aes::Aes192, U12, $size>::new(&raw.into());
            let mut msg = [42; 37];
            let tag = cipher
                .encrypt_inout_detached(&[8; 12].into(), &[1, 2, 3], msg.as_mut_slice().into())
                .unwrap();
            p.fields
                .push(("tagLength", Value::Number(tag.len() as u32 * 8)));
            let got = a.encrypt.unwrap()(&p, &key, &[42; 37]).unwrap();
            assert_eq!(got.as_slice(), [msg.as_slice(), tag.as_slice()].concat());
            p.fields.pop();
        }};
    }
    compare!(U4);
    compare!(U8);
    compare!(U12);
    compare!(U13);
    compare!(U14);
    compare!(U15);
    compare!(U16);
}

#[test]
fn retiring_context_discards_a_late_derivation() {
    use crate::webapi::jobs;
    use std::sync::mpsc::channel;
    let c = ctx();
    let g = c.raw();
    let (started, running) = channel();
    let (release, gate) = channel();
    let (dropped, observe) = channel();
    struct ResultGuard(std::sync::mpsc::Sender<()>);
    impl Drop for ResultGuard {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    jobs::run(
        g,
        jobs::Kind::Pbkdf2,
        move || {
            started.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(10)).unwrap();
            let mut bits = Bytes::new(vec![0; 32]);
            pbkdf2::pbkdf2_hmac::<sha2::Sha256>(b"key", b"salt", 100, &mut bits);
            (bits, ResultGuard(dropped))
        },
        |_, _| panic!("delivered to a retired context"),
    );
    running.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(jobs::has_inbox_work(g));
    // SAFETY: this test owns the context and no JS call is active.
    unsafe { crate::agent::destroy(g, None).unwrap() };
    release.send(()).unwrap();
    observe.recv_timeout(Duration::from_secs(10)).unwrap();
}

#[test]
fn derives_into_hmac_and_checks_errors_in_order() {
    run(
        &ctx(),
        r#"
      const alg={name:"HMAC",hash:"SHA-512"};
      eq((await subtle.generateKey(alg,false,["sign"])).algorithm.length,1024);
      await rejects(subtle.generateKey(alg,false,[]),"SyntaxError");
      await rejects(subtle.generateKey({...alg,length:0},false,["sign"]),"OperationError");
      for(const name of ["PBKDF2","HKDF"]){
        const p={name,iterations:2,hash:"SHA-256",salt:bytes(5),info:bytes(1)};
        const base=await subtle.importKey("raw",bytes(1),name,false,["deriveBits","deriveKey"]);
        await rejects(subtle.importKey("raw",bytes(1),name,true,["deriveBits"]),"SyntaxError");
        await rejects(subtle.exportKey("raw",base),"NotSupportedError");
        await rejects(subtle.deriveBits(p,base,null),"OperationError");
        await rejects(subtle.deriveBits(p,base,5),"OperationError");
        eq((await subtle.deriveBits(p,base,NaN)).byteLength,0);
        eq((await subtle.deriveBits(p,base,2**32+8)).byteLength,1);
        if(name==="HKDF") await rejects(subtle.deriveBits(p,base,-8),"OperationError");
        await rejects(subtle.deriveKey(p,base,{...alg,length:0},true,["sign"]),"TypeError");
        const k=await subtle.deriveKey(p,base,alg,true,["sign"]);
        eq(hex(await subtle.exportKey("raw",k)),hex(await subtle.deriveBits(p,base,1024)));
        if(name==="PBKDF2"){
          await rejects(subtle.deriveKey({...p,iterations:0},base,alg,true,[]),"OperationError");
        }else await rejects(subtle.deriveBits(p,base,256*256),"OperationError");
      }
    "#,
    );
}

mod pairs {
    use super::*;

    struct Toy(Jwk, Format);
    impl KeyMaterial for Toy {}

    fn key(p: &Params, kind: KeyKind, options: Options, jwk: Jwk, f: Format) -> Result<KeyHandle> {
        key_on(p, kind, options, jwk, f, "X")
    }

    fn key_on(
        p: &Params,
        kind: KeyKind,
        options: Options,
        jwk: Jwk,
        f: Format,
        curve: &'static str,
    ) -> Result<KeyHandle> {
        let params = KeyParams {
            named_curve: Some(curve),
            ..KeyParams::default()
        };
        KeyHandle::new(p.algorithm, params, kind, options, Box::new(Toy(jwk, f)))
    }

    fn pair(p: &Params, public: Options, private: Options) -> Result<KeyPair> {
        pair_on(p, public, private, "X")
    }

    fn pair_on(
        p: &Params,
        public: Options,
        private: Options,
        curve: &'static str,
    ) -> Result<KeyPair> {
        Ok(KeyPair {
            public: key_on(
                p,
                KeyKind::Public,
                public,
                Jwk::default(),
                Format::Raw,
                curve,
            )?,
            private: key_on(
                p,
                KeyKind::Private,
                private,
                Jwk::default(),
                Format::Raw,
                curve,
            )?,
        })
    }

    fn halves(p: &Params, opts: Options, public: &[&str], private: &[&str]) -> Result<KeyPair> {
        halves_on(p, opts, public, private, "X")
    }

    fn halves_on(
        p: &Params,
        opts: Options,
        public: &[&str],
        private: &[&str],
        curve: &'static str,
    ) -> Result<KeyPair> {
        let all: Vec<_> = public.iter().chain(private).copied().collect();
        opts.usages.only(&all)?;
        let public_opts = Options {
            extractable: true,
            usages: opts.usages.intersection(public),
        };
        let private_opts = Options {
            extractable: opts.extractable,
            usages: opts.usages.intersection(private),
        };
        pair_on(p, public_opts, private_opts, curve)
    }

    fn copy(j: &Jwk) -> Jwk {
        Jwk {
            alg: j.alg.clone(),
            crv: j.crv.clone(),
            d: j.d.clone(),
            ext: j.ext,
            k: j.k.clone(),
            key_ops: j.key_ops.clone(),
            kty: j.kty.clone(),
            r#priv: j.r#priv.clone(),
            r#pub: j.r#pub.clone(),
            usage: j.usage.clone(),
            x: j.x.clone(),
            y: j.y.clone(),
        }
    }

    const CURVE: &[Member] = &[Member("namedCurve", Idl::String, true)];
    const ANY_CURVE: &[Member] = &[Member("namedCurve", Idl::String, false)];

    pub static PAIR: Algorithm = Algorithm {
        params: &[
            ParamSet(Op::Generate, CURVE),
            ParamSet(Op::Import, ANY_CURVE),
        ],
        generate_pair: Some(|p, opts| {
            if p.string("namedCurve") != Some("X") {
                return Err(Error::unsupported("curve"));
            }
            halves(p, opts, &["verify"], &["sign"])
        }),
        import: Some(|p, f, data, opts| {
            let (kind, jwk) = match data {
                KeyData::Jwk(j) if j.d.is_some() || j.r#priv.is_some() => (KeyKind::Private, j),
                KeyData::Jwk(j) => (KeyKind::Public, j),
                KeyData::Raw(_)
                    if matches!(f, Format::Pkcs8 | Format::RawPrivate | Format::RawSeed) =>
                {
                    (KeyKind::Private, Jwk::default())
                }
                KeyData::Raw(_) => (KeyKind::Public, Jwk::default()),
            };
            key(p, kind, opts, jwk, f)
        }),
        export: Some(|k, f| {
            let toy = k.material::<Toy>()?;
            Ok(match f {
                Format::Jwk => KeyData::Jwk(copy(&toy.0)),
                _ => KeyData::Raw(Bytes::new(format!("{:?}", toy.1).into_bytes())),
            })
        }),
        sign: Some(|_, _, data| Ok(Bytes::new(data.to_vec()))),
        verify: Some(|_, _, sig, data| Ok(sig == data)),
        ..Algorithm::new("PAIR")
    };

    pub static AGREE: Algorithm = Algorithm {
        params: &[
            ParamSet(Op::Generate, CURVE),
            ParamSet(Op::Derive, &[Member("public", Idl::Key, true)]),
        ],
        generate_pair: Some(|p, opts| halves(p, opts, &[], &["deriveBits", "deriveKey"])),
        derive_bits: Some(|p, _, bits| {
            let peer = p.key("public").unwrap();
            let fill = if peer.kind == KeyKind::Public { 7 } else { 0 };
            Ok(Bytes::new(vec![fill; bits.unwrap_or(256) as usize / 8]))
        }),
        ..Algorithm::new("AGREE")
    };

    pub static KEM: Algorithm = Algorithm {
        generate_pair: Some(|p, opts| {
            halves(
                p,
                opts,
                &["encapsulateKey", "encapsulateBits"],
                &["decapsulateKey", "decapsulateBits"],
            )
        }),
        encapsulate: Some(|_, _| {
            Ok(Encapsulated {
                shared_key: Bytes::new(vec![9; 32]),
                ciphertext: Bytes::new(vec![1, 2, 3]),
            })
        }),
        decapsulate: Some(|_, _, ciphertext| {
            let fill = if ciphertext == [1, 2, 3] { 9 } else { 0 };
            Ok(Bytes::new(vec![fill; 32]))
        }),
        ..Algorithm::new("KEM")
    };

    pub static BROKEN: Algorithm = Algorithm {
        params: &[ParamSet(Op::Generate, CURVE)],
        generate_pair: Some(|p, opts| {
            let usages = |names: &[&str]| Usages::from_names(names.iter().copied()).unwrap();
            let (public, private) = match p.string("namedCurve").unwrap() {
                "hidden" => (
                    Options {
                        extractable: false,
                        usages: usages(&["verify"]),
                    },
                    opts,
                ),
                "extra" => (
                    Options {
                        extractable: true,
                        usages: usages(&["verify", "deriveBits"]),
                    },
                    opts,
                ),
                "renamed" => return halves(p, opts, &["verify"], &["sign"]),
                "misplaced" => (
                    Options {
                        extractable: true,
                        usages: usages(&["sign"]),
                    },
                    Options {
                        extractable: opts.extractable,
                        usages: usages(&["verify"]),
                    },
                ),
                "dropped" => (
                    Options {
                        extractable: true,
                        usages: Usages::default(),
                    },
                    Options {
                        extractable: opts.extractable,
                        usages: usages(&["sign"]),
                    },
                ),
                _ => {
                    let pair = pair(p, opts, opts)?;
                    return Ok(KeyPair {
                        public: pair.private,
                        private: pair.public,
                    });
                }
            };
            pair(p, public, private)
        }),
        ..Algorithm::new("BROKEN")
    };

    pub static LIAR: Algorithm = Algorithm {
        params: &[ParamSet(Op::Length, &[])],
        generate: Some(|p, opts| key(p, KeyKind::Public, opts, Jwk::default(), Format::Raw)),
        import: Some(|p, f, _, opts| key(p, KeyKind::Public, opts, Jwk::default(), f)),
        key_length: Some(|_| Ok(Some(128))),
        ..Algorithm::new("LIAR")
    };

    pub const WEAK: &str = "test advisory: the weak curve";
    pub const FAINT: &str = "test advisory: the faint curve";

    pub static WARY: Algorithm = Algorithm {
        params: &[ParamSet(Op::Generate, CURVE), ParamSet(Op::Import, CURVE)],
        generate_pair: Some(|p, opts| {
            let curve = match p.string("namedCurve") {
                Some("weak") => "weak",
                _ => "strong",
            };
            halves_on(p, opts, &["verify"], &["sign"], curve)
        }),
        import: Some(|p, f, _, opts| {
            let curve = match p.string("namedCurve") {
                Some("faint") => "faint",
                _ => "strong",
            };
            key_on(p, KeyKind::Public, opts, Jwk::default(), f, curve)
        }),
        sign: Some(|_, _, data| Ok(Bytes::new(data.to_vec()))),
        advisory: Some(|k| match k.named_curve {
            Some("weak") => Some(WEAK),
            Some("faint") => Some(FAINT),
            _ => None,
        }),
        ..Algorithm::new("WARY")
    };
}

fn with_rows(rows: &[&'static Algorithm]) -> Context {
    let mut registry = Registry::default();
    for row in rows {
        registry.register(row);
    }
    let c = Context::new();
    // SAFETY: the context is fresh and owned by this thread.
    unsafe {
        assert_eq!(crate::ffi::redjs_web_install(c.raw()), 0);
        assert_eq!(
            crate::webapi::install_with_crypto(c.raw(), "", "", registry),
            0
        );
    }
    c
}

#[test]
fn key_pairs_follow_the_method_rules() {
    run(
        &with_rows(&[&pairs::PAIR, &pairs::AGREE, &pairs::BROKEN]),
        r#"
      const reads=[];
      const pair=await subtle.generateKey({name:"pair",namedCurve:{toString(){reads.push("curve");return "X"}}},false,["verify","sign"]);
      eq(reads,["curve"]);
      eq(Object.keys(pair),["privateKey","publicKey"]);
      const {publicKey,privateKey}=pair;
      eq([publicKey.type,publicKey.extractable,publicKey.usages],["public",true,["verify"]]);
      eq([privateKey.type,privateKey.extractable,privateKey.usages],["private",false,["sign"]]);
      eq(publicKey.algorithm,{name:"PAIR",namedCurve:"X"});
      eq(Object.isFrozen(publicKey.algorithm),true);
      await rejects(subtle.generateKey({name:"PAIR",namedCurve:"Y"},true,["sign"]),"NotSupportedError");
      await rejects(subtle.generateKey({name:"PAIR"},true,["sign"]),"TypeError");
      await rejects(subtle.generateKey({name:"PAIR",namedCurve:"X"},true,["verify"]),"SyntaxError");
      await rejects(subtle.generateKey({name:"PAIR",namedCurve:"X"},true,["deriveBits"]),"SyntaxError");
      for(const namedCurve of ["hidden","extra","dropped","swapped","misplaced"])
        await rejects(subtle.generateKey({name:"BROKEN",namedCurve},true,["sign","verify"]),"OperationError");
      await rejects(subtle.exportKey("jwk",privateKey),"InvalidAccessError");
      eq(hex(await subtle.sign("PAIR",privateKey,bytes(5))),"05");
      await rejects(subtle.sign("PAIR",publicKey,bytes(5)),"InvalidAccessError");
      eq(await subtle.verify("PAIR",publicKey,bytes(5),bytes(5)),true);
      await rejects(subtle.verify("PAIR",privateKey,bytes(5),bytes(5)),"InvalidAccessError");
      const forged=await subtle.importKey("raw-public",bytes(1),"PAIR",true,["sign","verify"]);
      await rejects(subtle.sign("PAIR",forged,bytes(5)),"InvalidAccessError");
      const hidden=await subtle.importKey("pkcs8",bytes(1),"PAIR",false,["sign","verify"]);
      await rejects(subtle.verify("PAIR",hidden,bytes(5),bytes(5)),"InvalidAccessError");
      const clone=structuredClone(pair);
      eq(clone.privateKey!==privateKey && clone.privateKey.type==="private",true);
      eq(hex(await subtle.sign("PAIR",clone.privateKey,bytes(6))),"06");
      for(const f of ["raw","spki","pkcs8","raw-public","raw-private","raw-seed"]){
        const k=await subtle.importKey(f,bytes(1),"PAIR",true,["sign"]);
        eq(new TextDecoder().decode(await subtle.exportKey(f,k)).toLowerCase(),f.replace("-",""));
      }
      await rejects(subtle.importKey("raw-bogus",bytes(1),"PAIR",true,["sign"]),"TypeError");
    "#,
    );
}

#[test]
fn a_row_returning_the_wrong_kind_or_curve_is_an_operation_error() {
    run(
        &with_rows(&[&pairs::PAIR, &pairs::AGREE, &pairs::BROKEN, &pairs::LIAR]),
        r#"
      await rejects(subtle.importKey("raw-secret",bytes(1),"PAIR",true,["sign"]),"OperationError");
      eq((await subtle.importKey("raw-public",bytes(1),{name:"PAIR",namedCurve:"X"},true,["verify"])).type,"public");
      await rejects(subtle.importKey("raw-public",bytes(1),{name:"PAIR",namedCurve:"Y"},true,["verify"]),"OperationError");
      await rejects(subtle.importKey("jwk",{kty:"T",x:"X"},{name:"PAIR",namedCurve:"Y"},true,["verify"]),"OperationError");
      await rejects(subtle.generateKey({name:"BROKEN",namedCurve:"renamed"},true,["sign","verify"]),"OperationError");
      await rejects(subtle.generateKey("LIAR",true,["sign"]),"OperationError");
      await rejects(subtle.importKey("raw-secret",bytes(1),"LIAR",true,["sign"]),"OperationError");
      const a=await subtle.generateKey({name:"AGREE",namedCurve:"X"},false,["deriveKey"]);
      await rejects(subtle.deriveKey({name:"AGREE",public:a.publicKey},a.privateKey,"LIAR",true,["sign"]),"OperationError");
      const wrapping=await subtle.generateKey({name:"AES-GCM",length:128},false,["wrapKey","unwrapKey"]);
      const p={name:"AES-GCM",iv:bytes(1)};
      const k=await subtle.importKey("pkcs8",bytes(1),"PAIR",true,["sign"]);
      const wrapped=await subtle.wrapKey("pkcs8",k,wrapping,p);
      eq((await subtle.unwrapKey("pkcs8",wrapped,wrapping,p,"PAIR",true,["sign"])).type,"private");
      await rejects(subtle.unwrapKey("pkcs8",wrapped,wrapping,p,{name:"PAIR",namedCurve:"Y"},true,["sign"]),"OperationError");
    "#,
    );
}

#[test]
fn a_key_advisory_is_said_once_for_the_parameters_its_row_names() {
    let said = |msg| super::advisories().iter().filter(|m| **m == msg).count();
    run(
        &with_rows(&[&pairs::WARY]),
        r#"
      await subtle.generateKey({name:"WARY",namedCurve:"strong"},false,["sign"]);
      await subtle.importKey("raw",bytes(1),{name:"WARY",namedCurve:"strong"},false,[]);
      for(let i=0;i<3;i++){
        const {privateKey}=await subtle.generateKey({name:"WARY",namedCurve:"weak"},false,["sign"]);
        await subtle.sign("WARY",privateKey,bytes(1));
      }
      await subtle.importKey("raw",bytes(1),{name:"WARY",namedCurve:"faint"},false,[]);
    "#,
    );
    assert_eq!(said(pairs::WEAK), 1);
    assert_eq!(said(pairs::FAINT), 1);
    assert!(super::advisories().iter().all(|m| !m.contains("strong")));
}

#[test]
fn jwk_members_pass_through_in_dictionary_order() {
    run(
        &with_rows(&[&pairs::PAIR]),
        r#"
      const jwk={alg:"A",crv:"C",d:"D",ext:true,k:"K",key_ops:["sign"],kty:"T",priv:"P",pub:"Q",use:"sig",x:"X",y:"Y"};
      const reads=[];
      const proxy=new Proxy(jwk,{get(t,name){if(typeof name==="string")reads.push(name);return t[name]}});
      const k=await subtle.importKey("jwk",proxy,"PAIR",true,["sign"]);
      eq(reads,Object.keys(jwk));
      eq(k.type,"private");
      eq(await subtle.exportKey("jwk",k),jwk);
      const pub=await subtle.importKey("jwk",{kty:"T",x:"X"},"PAIR",true,["verify"]);
      eq([pub.type,await subtle.exportKey("jwk",pub)],["public",{kty:"T",x:"X"}]);
      const wrapping=await subtle.generateKey({name:"AES-GCM",length:128},false,["wrapKey","unwrapKey"]);
      const p={name:"AES-GCM",iv:bytes(1)};
      const wrapped=await subtle.wrapKey("jwk",k,wrapping,p);
      const back=await subtle.unwrapKey("jwk",wrapped,wrapping,p,"PAIR",true,["sign"]);
      eq(await subtle.exportKey("jwk",back),jwk);
      const raw=await subtle.importKey("raw-secret",bytes(1,2),{name:"HMAC",hash:"SHA-256"},true,["sign"]);
      eq(hex(await subtle.exportKey("raw-secret",raw)),"0102");
      await rejects(subtle.importKey("raw-public",bytes(1,2),{name:"HMAC",hash:"SHA-256"},true,["sign"]),"NotSupportedError");
    "#,
    );
}

#[test]
fn derivation_checks_the_peer_key() {
    run(
        &with_rows(&[&pairs::AGREE, &pairs::PAIR]),
        r#"
      const a=await subtle.generateKey({name:"AGREE",namedCurve:"X"},false,["deriveBits","deriveKey"]);
      const b=await subtle.generateKey({name:"AGREE",namedCurve:"X"},false,["deriveBits"]);
      eq(a.publicKey.usages,[]);
      eq(hex(await subtle.deriveBits({name:"AGREE",public:b.publicKey},a.privateKey,16)),"0707");
      const key=await subtle.deriveKey({name:"AGREE",public:b.publicKey},a.privateKey,{name:"HMAC",hash:"SHA-256",length:256},true,["sign"]);
      eq(hex(await subtle.exportKey("raw",key)),"07".repeat(32));
      await rejects(subtle.deriveBits({name:"AGREE",public:{}},a.privateKey,8),"TypeError");
      await rejects(subtle.deriveBits({name:"AGREE"},a.privateKey,8),"TypeError");
      await rejects(subtle.deriveBits({name:"AGREE",public:b.privateKey},a.privateKey,8),"InvalidAccessError");
      const other=await subtle.generateKey({name:"PAIR",namedCurve:"X"},true,["verify","sign"]);
      await rejects(subtle.deriveBits({name:"AGREE",public:other.publicKey},a.privateKey,8),"InvalidAccessError");
      await rejects(subtle.deriveBits({name:"AGREE",public:b.publicKey},b.publicKey,8),"InvalidAccessError");
    "#,
    );
}

#[test]
fn encapsulation_follows_the_method_rules() {
    run(
        &with_rows(&[&pairs::KEM, &pairs::PAIR]),
        r#"
      const all=["encapsulateKey","encapsulateBits","decapsulateKey","decapsulateBits"];
      const {publicKey,privateKey}=await subtle.generateKey("KEM",false,all);
      eq([publicKey.usages,privateKey.usages],[all.slice(0,2),all.slice(2)]);
      const bits=await subtle.encapsulateBits("KEM",publicKey);
      eq(Object.keys(bits),["ciphertext","sharedKey"]);
      eq([hex(bits.ciphertext),hex(bits.sharedKey)],["010203","09".repeat(32)]);
      eq(hex(await subtle.decapsulateBits("KEM",privateKey,bits.ciphertext)),"09".repeat(32));
      eq(hex(await subtle.decapsulateBits("KEM",privateKey,bytes(1,2,4))),"00".repeat(32));
      const {sharedKey,ciphertext}=await subtle.encapsulateKey("KEM",publicKey,{name:"HMAC",hash:"SHA-256"},true,["sign"]);
      eq([sharedKey.type,sharedKey.extractable,sharedKey.usages,sharedKey.algorithm.length],["secret",true,["sign"],256]);
      eq([hex(ciphertext),hex(await subtle.exportKey("raw",sharedKey))],["010203","09".repeat(32)]);
      const aes=await subtle.decapsulateKey("KEM",privateKey,ciphertext,"AES-GCM",false,["decrypt"]);
      eq([aes.type,aes.extractable,aes.algorithm],["secret",false,{name:"AES-GCM",length:256}]);
      await rejects(subtle.encapsulateBits("KEM",privateKey),"InvalidAccessError");
      await rejects(subtle.decapsulateBits("KEM",publicKey,ciphertext),"InvalidAccessError");
      await rejects(subtle.encapsulateKey("KEM",publicKey,{name:"HMAC",hash:"SHA-256"},true,[]),"SyntaxError");
      await rejects(subtle.decapsulateKey("KEM",privateKey,ciphertext,"KEM",true,["decapsulateBits"]),"NotSupportedError");
      await rejects(subtle.encapsulateBits("PAIR",publicKey),"NotSupportedError");
      await rejects(subtle.decapsulateBits("KEM",privateKey,{}),"TypeError");
      await rejects(subtle.encapsulateKey("KEM",publicKey),"TypeError");
      const bitsOnly=await subtle.generateKey("KEM",false,["encapsulateBits","decapsulateBits"]);
      await rejects(subtle.encapsulateKey("KEM",bitsOnly.publicKey,"AES-GCM",true,["encrypt"]),"InvalidAccessError");
      await rejects(subtle.decapsulateKey("KEM",bitsOnly.privateKey,ciphertext,"AES-GCM",true,["encrypt"]),"InvalidAccessError");
      const reads=[];
      const late=bytes(0,2,3);
      const name={toString(){reads.push("name");late[0]=1;return "KEM"}};
      const shared={get name(){reads.push("shared");return "HMAC"},get hash(){return "SHA-256"}};
      const k=await subtle.decapsulateKey({name},privateKey,late,shared,true,["verify"]);
      eq(reads,["name","name","shared","shared"]);
      eq(hex(await subtle.exportKey("raw",k)),"09".repeat(32));
    "#,
    );
}

#[test]
fn the_default_registry_has_no_encapsulation() {
    run(
        &with_rows(&[]),
        r#"
      const key=await subtle.generateKey({name:"HMAC",hash:"SHA-256"},false,["sign"]);
      for(const name of ["ML-KEM-512","ML-KEM-768","ML-KEM-1024"]){
        await rejects(subtle.encapsulateBits(name,key),"NotSupportedError");
        await rejects(subtle.encapsulateKey(name,key,"AES-GCM",true,["encrypt"]),"NotSupportedError");
        await rejects(subtle.decapsulateBits(name,key,bytes(1)),"NotSupportedError");
        await rejects(subtle.decapsulateKey(name,key,bytes(1),"AES-GCM",true,["encrypt"]),"NotSupportedError");
        await rejects(subtle.generateKey(name,true,["decapsulateBits"]),"NotSupportedError");
      }
      await rejects(subtle.importKey("raw",bytes(1),{name:"HMAC",hash:"SHA-256"},true,["encapsulateBits"]),"SyntaxError");
    "#,
    );
}

#[test]
fn registry_is_a_snapshot() {
    static EXTRA: Algorithm = Algorithm {
        digest: Some(|_, b| Ok(Bytes::new(b.to_vec()))),
        ..Algorithm::new("ECHO")
    };
    static WRONG: Algorithm = Algorithm {
        generate: Some(|p, _| {
            KeyHandle::new(
                p.algorithm,
                KeyParams::default(),
                KeyKind::Secret,
                Options {
                    extractable: true,
                    usages: Usages::from_names(["sign"])?,
                },
                Box::new(Bytes::default()),
            )
        }),
        import: Some(|_, _, _, opts| {
            KeyHandle::new(
                &EXTRA,
                KeyParams::default(),
                KeyKind::Secret,
                opts,
                Box::new(Bytes::default()),
            )
        }),
        ..Algorithm::new("WRONG")
    };
    let mut registry = Registry::default();
    registry.register(&WRONG);
    let c = Context::new();
    registry.register(&EXTRA);
    // SAFETY: the context is fresh and owned by this thread.
    unsafe {
        assert_eq!(crate::ffi::redjs_web_install(c.raw()), 0);
        assert_eq!(
            crate::webapi::install_with_crypto(c.raw(), "", "", registry),
            0
        );
    }
    run(
        &c,
        r#"eq(hex(await subtle.digest("echo",bytes(1,2))),"0102");
        await rejects(subtle.generateKey("wrong",false,["sign"]),"OperationError");
        await rejects(subtle.generateKey("wrong",true,["verify"]),"OperationError");
        await rejects(subtle.importKey("raw",bytes(1),"wrong",true,["sign"]),"OperationError");"#,
    );
    run(
        &ctx(),
        r#"await rejects(subtle.digest("ECHO",bytes()),"NotSupportedError")"#,
    );
}

#[cfg(feature = "indexeddb")]
#[test]
fn indexeddb_put_refuses_a_key() {
    run(
        &ctx(),
        r#"
      const key=await subtle.generateKey({name:"HMAC",hash:"SHA-256"},false,["sign"]);
      await new Promise((resolve,reject)=>{
        const req=indexedDB.open("key-storage",1);
        req.onupgradeneeded=()=>req.result.createObjectStore("test");
        req.onerror=()=>reject(req.error);
        req.onsuccess=()=>{
          const store=req.result.transaction("test","readwrite").objectStore("test");
          try {store.put(key,1);reject(Error("stored key"))}
          catch(e){if(e.name==="DataCloneError")resolve();else reject(e)}
          finally {req.result.close()}
        };
      });
    "#,
    );
}

#[cfg(feature = "workers")]
#[test]
fn worker_signs_with_a_cloned_nonextractable_key() {
    run(
        &ctx(),
        r#"
      const k=await subtle.generateKey({name:"HMAC",hash:"SHA-256"},false,["sign"]);
      const w=new Worker("data:text/javascript;base64,"+btoa("onmessage=async e=>postMessage(await crypto.subtle.sign('HMAC',e.data,new Uint8Array([9])))"));
      try {
        const got=new Promise((resolve,reject)=>{w.onmessage=e=>resolve(e.data);w.onerror=reject});
        w.postMessage(k);
        eq(hex(await got),hex(await subtle.sign("HMAC",k,bytes(9))));
      }finally{w.terminate()}
    "#,
    );
}

#[test]
fn pbkdf2_leaves_timers_and_large_digests_runnable() {
    let c = ctx();
    let iterations = if cfg!(debug_assertions) {
        30000
    } else {
        1_000_000
    };
    s(&c, &format!("globalThis.iterations={iterations}"));
    run(
        &c,
        r#"
      const k=await subtle.importKey("raw",bytes(1),"PBKDF2",false,["deriveBits"]);
      const pending=subtle.deriveBits({name:"PBKDF2",iterations,hash:"SHA-256",salt:bytes(1)},k,256);
      const other=Promise.all([new Promise(r=>setTimeout(r,0)),subtle.digest("SHA-256",new Uint8Array(131072))]);
      eq(await Promise.race([pending.then(()=>false),other.then(()=>true)]),true);
      await pending;
    "#,
    );
}
