use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Phase {
    Call,
    Step,
    Inverse,
    Value,
    Final,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Operation {
    Insert,
    Delete,
    Update,
}
#[derive(Default)]
pub struct FunctionOptions {
    pub arity: i32,
    pub deterministic: bool,
    pub direct_only: bool,
    pub innocuous: bool,
}
pub(super) type HookFn = Box<dyn Fn(Operation, &str, &str, i64) + Send>;
type Callback = Box<dyn Fn(Phase, &mut u64, &[Value]) -> Result<Value, String> + Send>;

unsafe extern "C" fn destroy(p: Ptr) {
    // SAFETY: SQLite calls the destructor once even if registration fails.
    let _ = catch_unwind(|| unsafe { drop(Box::from_raw(p.cast::<Callback>())) });
}
unsafe extern "C" fn hook(
    data: Ptr,
    op: i32,
    schema: *const c_char,
    table: *const c_char,
    id: i64,
) {
    // SAFETY: the strings and callback are live for this invocation.
    let _ = catch_unwind(|| unsafe {
        let f = &*data.cast::<HookFn>();
        f(
            match op {
                18 => Operation::Insert,
                9 => Operation::Delete,
                _ => Operation::Update,
            },
            &text(schema).unwrap_or_default(),
            &text(table).unwrap_or_default(),
            id,
        );
    });
}
impl Connection {
    pub fn update_hook(&mut self, f: impl Fn(Operation, &str, &str, i64) + Send + 'static) {
        let mut data = Box::new(Box::new(f) as HookFn);
        // SAFETY: retain the boxed callback at a stable address until close.
        unsafe { rjs_sql_update_hook(self.raw, Some(hook), ptr::from_mut(&mut *data).cast()) }
        self.hook = Some(data)
    }
    pub fn function(
        &self,
        name: &str,
        opts: FunctionOptions,
        f: impl Fn(&[Value]) -> Result<Value, String> + Send + 'static,
    ) -> Result<(), Error> {
        self.register(
            name,
            opts,
            false,
            false,
            Box::new(move |_, _, args| f(args)),
        )
    }
    pub fn aggregate(
        &self,
        name: &str,
        opts: FunctionOptions,
        window: bool,
        f: impl Fn(Phase, &mut u64, &[Value]) -> Result<Value, String> + Send + 'static,
    ) -> Result<(), Error> {
        self.register(name, opts, true, window, Box::new(f))
    }
    fn register(
        &self,
        name: &str,
        opts: FunctionOptions,
        aggregate: bool,
        window: bool,
        f: Callback,
    ) -> Result<(), Error> {
        let name = cstring(name)?;
        let flags = if opts.deterministic { 0x800 } else { 0 }
            | if opts.direct_only { 0x80000 } else { 0 }
            | if opts.innocuous { 0x200000 } else { 0 };
        let data = Box::into_raw(Box::new(f)).cast();
        // SAFETY: SQLite takes ownership of data and calls destroy on replacement or close.
        self.check(unsafe {
            rjs_sql_function(
                self.raw,
                name.as_ptr(),
                opts.arity,
                flags,
                data,
                if aggregate { step } else { scalar },
                aggregate.then_some(finish),
                window.then_some(value),
                window.then_some(inverse),
                destroy,
            )
        })
    }
}
unsafe extern "C" fn scalar(c: Ptr, n: i32, args: *const Ptr) {
    invoke(c, Phase::Call, n, args)
}
unsafe extern "C" fn step(c: Ptr, n: i32, args: *const Ptr) {
    invoke(c, Phase::Step, n, args)
}
unsafe extern "C" fn inverse(c: Ptr, n: i32, args: *const Ptr) {
    invoke(c, Phase::Inverse, n, args)
}
unsafe extern "C" fn value(c: Ptr) {
    invoke(c, Phase::Value, 0, ptr::null())
}
unsafe extern "C" fn finish(c: Ptr) {
    invoke(c, Phase::Final, 0, ptr::null())
}
fn invoke(c: Ptr, phase: Phase, n: i32, args: *const Ptr) {
    // SAFETY: SQLite supplies n values and the registered callback. Aggregate storage is
    // aligned, zero-initialized, and unique to this group until xFinal.
    let result = catch_unwind(|| unsafe {
        let f = &*rjs_sql_user_data(c).cast::<Callback>();
        let values = (0..n)
            .map(|i| {
                let v = *args.add(i as usize);
                match rjs_sql_value_type(v) {
                    1 => Value::Integer(rjs_sql_value_i64(v)),
                    2 => Value::Real(rjs_sql_value_f64(v)),
                    3 => Value::Text(
                        String::from_utf8_lossy(&bytes(
                            rjs_sql_value_text(v),
                            rjs_sql_value_bytes(v),
                        ))
                        .into_owned(),
                    ),
                    4 => Value::Blob(bytes(rjs_sql_value_blob(v), rjs_sql_value_bytes(v))),
                    _ => Value::Null,
                }
            })
            .collect::<Vec<_>>();
        let mut scalar = 0;
        let acc = if phase == Phase::Call {
            &mut scalar
        } else {
            rjs_sql_aggregate_context(c, 8)
                .cast::<u64>()
                .as_mut()
                .ok_or("Cannot allocate aggregate state")?
        };
        f(phase, acc, &values)
    })
    .unwrap_or_else(|_| Err("SQLite callback failed".into()));
    // SAFETY: C uses SQLITE_TRANSIENT and copies each result before its buffer drops.
    unsafe {
        match result {
            Ok(Value::Null) => rjs_sql_result_null(c),
            Ok(Value::Integer(i)) => rjs_sql_result_i64(c, i),
            Ok(Value::Real(f)) => rjs_sql_result_f64(c, f),
            Ok(Value::Text(s)) => rjs_sql_result_text(c, s.as_ptr().cast(), s.len() as u64),
            Ok(Value::Blob(b)) => rjs_sql_result_blob(c, b.as_ptr(), b.len() as u64),
            Err(msg) => {
                let n = msg.floor_char_boundary(i32::MAX as usize);
                rjs_sql_result_error(c, msg.as_ptr().cast(), n as i32)
            }
        }
    }
}
