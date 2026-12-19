use redjs::sqlite::*;
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

struct Fixture {
    path: std::path::PathBuf,
    scope: Scope,
    checks: Arc<AtomicUsize>,
}
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "redjs-sql-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        let checks = Arc::new(AtomicUsize::new(0));
        let counter = checks.clone();
        let base = path.clone();
        let scope = Scope::new(Some(path.clone()), move |p, a, o| {
            if matches!(o, Origin::Main) {
                counter.fetch_add(1, Ordering::Relaxed);
            }
            if p.parent() != Some(&base)
                || p.ends_with("denied")
                || p.ends_with("read") && a == Access::Write
            {
                return Err(Refusal(p.display().to_string()));
            }
            Ok(())
        });
        Self {
            path,
            scope,
            checks,
        }
    }
    fn open(&self, name: &str) -> Rc<Connection> {
        Rc::new(Connection::open(&self.scope, name, &OpenOptions::default()).unwrap())
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
fn one(db: &Rc<Connection>, sql: &str) -> Value {
    let s = db.prepare(sql).unwrap();
    assert!(s.step().unwrap());
    s.column(0)
}

#[test]
fn values_modes_and_errors() {
    let t = Fixture::new();
    let options = OpenOptions {
        create: false,
        ..Default::default()
    };
    assert_eq!(
        Connection::open(&t.scope, "absent", &options)
            .err()
            .unwrap()
            .primary,
        14
    );
    let db = t.open("test");
    assert_eq!(one(&db, "PRAGMA journal_mode"), Value::Text("wal".into()));
    db.exec("create table a(n unique);insert into a values(1)")
        .unwrap();
    assert_eq!(
        db.exec("insert into a values(1)").unwrap_err().extended,
        2067
    );
    assert_eq!(db.exec("SELECT nope").unwrap_err().offset, 7);
    let s = db.prepare("select ?").unwrap();
    for v in [
        Value::Integer(i64::MAX),
        Value::Integer(i64::MIN),
        Value::Real(f64::MAX),
        Value::Real(f64::INFINITY),
        Value::Blob(vec![]),
        Value::Text("a\0b".into()),
    ] {
        s.bind(1, v.as_ref()).unwrap();
        assert!(s.step().unwrap());
        assert_eq!(s.column(0), v);
        s.reset()
    }
    drop(s);
    drop(db);
    let db = Connection::open(
        &t.scope,
        "test",
        &OpenOptions {
            immutable: true,
            ..options
        },
    )
    .unwrap();
    assert!(db.readonly());
    assert!(db.exec("insert into a values(2)").is_err());
    let before = t.checks.load(Ordering::Relaxed);
    let _ = db.exec("ATTACH 'file:denied?vfs=memdb' AS other");
    assert!(t.checks.load(Ordering::Relaxed) > before);
    assert!(!t.path.join("denied").exists());
}
#[test]
fn files_and_hot_journal() {
    let t = Fixture::new();
    let db = t.open("main");
    db.exec("PRAGMA journal_mode=delete; create table a(x)")
        .unwrap();
    for _ in 0..1000 {
        db.exec("insert into a values(1)").unwrap()
    }
    assert_eq!(t.checks.load(Ordering::Relaxed), 1);
    for sql in ["attach 'denied' as other", "vacuum into 'denied'"] {
        assert_eq!(db.exec(sql).unwrap_err().primary, 3)
    }
    db.exec("attach 'other' as other;create table other.a(n);detach other")
        .unwrap();
    assert!(t.path.join("other").exists());
    std::fs::rename(t.path.join("other"), t.path.join("read")).unwrap();
    db.exec("attach 'read' as ro;select * from ro.a").unwrap();
    assert_eq!(
        db.exec("insert into ro.a values(1)").unwrap_err().primary,
        8
    );
}
#[test]
fn encryption() {
    let t = Fixture::new();
    let spill = "pragma temp_store=file;drop table if exists temp.tt;create temp table tt(b);insert into tt values(zeroblob(8000000));drop table tt";
    t.open("plain").exec(spill).unwrap();
    let isolated = Scope::isolated(|_, _, _| Ok(()));
    let memory = Connection::open(&isolated, "", &Default::default()).unwrap();
    assert!(memory.exec(spill).is_err());
    let upgraded = t.open("upgraded");
    upgraded.exec("create table a(n)").unwrap();
    upgraded.rekey(Some(&[3; 32])).unwrap();
    assert!(upgraded.exec("pragma temp_store=file;create temp table tt(b);insert into tt values(zeroblob(8000000))").is_err());
    let options = OpenOptions {
        key: Some([3; 32]),
        ..Default::default()
    };
    let db = Rc::new(Connection::open(&t.scope, "keyed", &options).unwrap());
    db.exec("create table a(x);insert into a values('secret-marker');pragma wal_checkpoint(truncate);insert into a values('secret-marker')").unwrap();
    for file in ["keyed", "keyed-wal"] {
        let data = std::fs::read(t.path.join(file)).unwrap();
        assert!(data.len() > 100);
        assert!(!data.windows(13).any(|s| s == b"secret-marker"));
    }
    assert_eq!(
        Connection::open(
            &t.scope,
            "keyed",
            &OpenOptions {
                key: Some([4; 32]),
                ..Default::default()
            }
        )
        .err()
        .unwrap()
        .primary,
        26
    );
    db.rekey(Some(&[5; 32])).unwrap();
    assert_eq!(one(&db, "PRAGMA journal_mode"), Value::Text("wal".into()));
    drop(db);
    let db = Rc::new(
        Connection::open(
            &t.scope,
            "keyed",
            &OpenOptions {
                key: Some([5; 32]),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    assert_eq!(one(&db, "select count(*) from a"), Value::Integer(2));
    assert!(db.exec("pragma temp_store=file;create temp table tempdata(b);insert into tempdata values(zeroblob(8000000))").is_err());
    for sql in [
        "pragma key='x'",
        "pragma rekey='x'",
        "pragma hexkey='00'",
        "attach 'other' as other key 'x'",
        "pragma hard_heap_limit=1",
    ] {
        assert!(db.exec(sql).is_err(), "{sql}");
    }
    upgraded
        .exec("attach 'inherits' as inherits;create table inherits.b(x)")
        .unwrap();
    upgraded.rekey(None).unwrap();
    assert!(upgraded.exec(spill).is_err());
    upgraded.exec("detach inherits").unwrap();
    upgraded.exec(spill).unwrap();
}
#[test]
fn images_and_backup() {
    let t = Fixture::new();
    let db = t.open("src");
    db.exec("create table a(b);insert into a values(zeroblob(100000))")
        .unwrap();
    let mut src = Connection::open(&t.scope, "", &Default::default()).unwrap();
    src.deserialize(&db.serialize("main").unwrap(), false)
        .unwrap();
    let mut dst = Connection::open(&t.scope, "dst", &Default::default()).unwrap();
    dst.exec("create table old(x)").unwrap();
    assert!(!Backup::new(&src, &mut dst).unwrap().step(1).unwrap().0);
    dst.exec("select * from old").unwrap();
    let mut backup = Backup::new(&src, &mut dst).unwrap();
    while !backup.step(3).unwrap().0 {}
    drop(backup);
    assert_eq!(
        one(&Rc::new(dst), "select length(b) from a"),
        Value::Integer(100000)
    );
}
#[test]
fn page_sizes_and_backup() {
    let t = Fixture::new();
    let plain = OpenOptions {
        wal: false,
        ..Default::default()
    };
    let src = Connection::open(&t.scope, "big-pages", &plain).unwrap();
    src.exec("pragma page_size=8192;create table a(b);insert into a values(zeroblob(50000))")
        .unwrap();
    let mut image = Connection::open(&t.scope, "", &Default::default()).unwrap();
    image
        .deserialize(&src.serialize("main").unwrap(), true)
        .unwrap();
    for (name, source) in [("from-file", &src), ("from-image", &image)] {
        let mut dst = Connection::open(&t.scope, name, &plain).unwrap();
        assert!(dst.created());
        assert!(Backup::new(source, &mut dst).unwrap().step(0).unwrap().0);
        dst.exec("pragma journal_mode=wal").unwrap();
        let dst = Rc::new(dst);
        assert_eq!(one(&dst, "pragma page_size"), Value::Integer(8192));
        assert_eq!(one(&dst, "pragma journal_mode"), Value::Text("wal".into()));
        assert_eq!(one(&dst, "select length(b) from a"), Value::Integer(50000));
    }
}
#[test]
fn callbacks() {
    let t = Fixture::new();
    let db = t.open("");
    db.function("answer", Default::default(), |_| Ok(Value::Integer(42)))
        .unwrap();
    assert_eq!(one(&db, "select answer()"), Value::Integer(42));
    db.exec("create view v as select answer() as a").unwrap();
    assert!(db.exec("select * from v").is_err());
    assert!(db
        .exec("pragma writable_schema=on;delete from sqlite_schema")
        .is_err());
    db.exec("pragma trusted_schema=on").unwrap();
    assert_eq!(one(&db, "select a from v"), Value::Integer(42));
    for window in [false, true] {
        db.aggregate("total_rows", Default::default(), window, |phase, acc, _| {
            match phase {
                Phase::Step => *acc += 1,
                Phase::Inverse => *acc -= 1,
                _ => {}
            }
            Ok(Value::Integer(*acc as i64))
        })
        .unwrap();
        assert_eq!(
            one(&db, "select total_rows() from (values(1),(2))"),
            Value::Integer(2)
        );
        if window {
            assert_eq!(one(&db,"select total_rows() over (rows current row) from (values(1),(2)) limit 1 offset 1"),Value::Integer(1));
        }
        db.aggregate("bad", Default::default(), window, |_, _, _| {
            Err("bad".into())
        })
        .unwrap();
        assert_eq!(db.exec("select bad()").unwrap_err().primary, 1);
    }
    db.function("bad", Default::default(), |_| panic!())
        .unwrap();
    assert_eq!(db.exec("select bad()").unwrap_err().primary, 1);
}

#[test]
fn keyed_images_and_backups() {
    let t = Fixture::new();
    let options = OpenOptions {
        key: Some([7; 32]),
        ..Default::default()
    };
    let db = Connection::open(&t.scope, "secret", &options).unwrap();
    db.exec("create table a(x);insert into a values('public image')")
        .unwrap();
    let image = db.serialize("main").unwrap();
    assert!(image.windows(12).any(|s| s == b"public image"));
    let mut memory = Connection::open(&t.scope, "", &Default::default()).unwrap();
    memory.deserialize(&image, false).unwrap();
    memory.exec("select * from a").unwrap();
    assert_eq!(memory.exec("attach 'denied' as x").unwrap_err().primary, 3);
    let file = t.open("source-wal");
    file.exec("create table a(x);insert into a values('public image')")
        .unwrap();
    for (name, key, source) in [
        ("encrypted-wal-copy", Some([1; 32]), file.as_ref()),
        ("plain", None, &db),
        ("other-key", Some([9; 32]), &db),
        ("encrypt", Some([6; 32]), &memory),
    ] {
        let target = OpenOptions {
            key,
            ..Default::default()
        };
        let mut dst = Connection::open(&t.scope, name, &target).unwrap();
        assert!(Backup::new(source, &mut dst).unwrap().step(0).unwrap().0);
        drop(dst);
        let data = std::fs::read(t.path.join(name)).unwrap();
        assert_eq!(
            data.windows(12).any(|s| s == b"public image"),
            key.is_none()
        );
        let reopened = Connection::open(&t.scope, name, &target).unwrap();
        assert_eq!(
            one(&Rc::new(reopened), "select x from a"),
            Value::Text("public image".into())
        );
    }
}
#[test]
fn general_build() {
    let t = Fixture::new();
    let db = t.open("");
    db.exec("create virtual table docs using fts5(title);insert into docs values('sqlite')")
        .unwrap();
    assert_eq!(one(&db,"select json_array(title, sqrt(4),date('2020-01-02')) from docs where docs match 'sqlite'"),Value::Text("[\"sqlite\",2.0,\"2020-01-02\"]".into()));
}

#[test]
fn interrupt_is_safe_after_close() {
    use std::sync::Barrier;
    let t = Fixture::new();
    let mut db = Connection::open(&t.scope, "", &Default::default()).unwrap();
    let handle = db.interrupt_handle();
    let ready = Arc::new(Barrier::new(2));
    let progress = ready.clone();
    let once = std::sync::Once::new();
    db.progress_handler(None, move || {
        once.call_once(|| {
            progress.wait();
            progress.wait();
        });
        false
    });
    let worker = std::thread::spawn(move || {
        let result = db.exec(
            "with recursive c(n) as (values(0) union all select n+1 from c) select sum(n) from c",
        );
        assert_eq!(result.unwrap_err().primary, 9);
        db.exec("select 1").unwrap();
        db.close().unwrap();
    });
    ready.wait();
    handle.interrupt();
    ready.wait();
    worker.join().unwrap();
    handle.interrupt();
}

#[test]
fn prepare_next_follows_sqlite_boundaries() {
    let t = Fixture::new();
    let db = t.open("");
    let (st, tail) = db.prepare_next("select 'λ;'; select 2").unwrap();
    assert!(st.step().unwrap());
    assert_eq!(st.column(0), Value::Text("λ;".into()));
    assert_eq!(one(&db, tail), Value::Integer(2));
    assert!(db.prepare_next("select 1;\0select 2").is_err());
}

#[test]
fn busy_handler_observes_interrupt() {
    let t = Fixture::new();
    let writer = t.open("busy");
    writer.exec("create table t(x);begin immediate").unwrap();
    let mut db = Connection::open(&t.scope, "busy", &Default::default()).unwrap();
    let interrupt = db.interrupt_handle();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    db.busy_handler(move |_| {
        let n = seen.fetch_add(1, Ordering::Relaxed);
        interrupt.interrupt();
        n == 0
    })
    .unwrap();
    assert!(db.exec("pragma busy_timeout=1000").is_err());
    assert!(matches!(
        db.exec("begin immediate").unwrap_err().primary,
        5 | 9
    ));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    writer.exec("commit").unwrap();
    db.exec("begin immediate; commit").unwrap();
}
