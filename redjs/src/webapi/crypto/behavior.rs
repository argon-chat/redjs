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

pub(super) fn run(c: &Context, body: &str) -> usize {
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
    for i in 1.. {
        // SAFETY: this test owns the context on its JS thread.
        unsafe { crate::ffi::redjs_pump(c.raw(), 7, &mut Default::default()) };
        let result = s(c, "testResult");
        if result != "null" {
            assert_eq!(result, "pass");
            return i;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "promise did not settle"
        );
        std::thread::yield_now();
    }
    unreachable!()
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
    crate::context::forget(g);
    release.send(()).unwrap();
    observe.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(!jobs::has_inbox_work(g));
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
    run(
        &ctx(),
        r#"
      const k=await subtle.importKey("raw",bytes(1),"PBKDF2",false,["deriveBits"]);
      const pending=subtle.deriveBits({name:"PBKDF2",iterations:30000,hash:"SHA-256",salt:bytes(1)},k,256);
      const other=Promise.all([new Promise(r=>setTimeout(r,0)),subtle.digest("SHA-256",new Uint8Array(131072))]);
      eq(await Promise.race([pending.then(()=>false),other.then(()=>true)]),true);
      await pending;
    "#,
    );
}
