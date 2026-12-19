use super::*;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}
pub enum ValueRef<'a> {
    Null,
    Integer(i64),
    Real(f64),
    Text(&'a str),
    Latin1(&'a [u8]),
    Utf16(&'a [u16]),
    Blob(&'a [u8]),
}
impl Value {
    pub fn as_ref(&self) -> ValueRef<'_> {
        match self {
            Self::Null => ValueRef::Null,
            Self::Integer(n) => ValueRef::Integer(*n),
            Self::Real(n) => ValueRef::Real(*n),
            Self::Text(s) => ValueRef::Text(s),
            Self::Blob(b) => ValueRef::Blob(b),
        }
    }
}

pub struct Statement {
    raw: Ptr,
    db: Rc<Connection>,
}
impl Connection {
    /// Prepares the first statement and returns the unconsumed SQL, using SQLite's parser.
    pub fn prepare_next<'a>(self: &Rc<Self>, sql: &'a str) -> Result<(Statement, &'a str), Error> {
        if sql.is_empty() {
            return Err(Error::new(1, "Provide a non-empty SQL statement"));
        }
        if sql.contains('\0') {
            return Err(Error::new(21, "SQLite names and SQL cannot contain NUL"));
        }
        let n = i32::try_from(sql.len()).map_err(|_| Error::new(18, "SQL text is too long"))?;
        let mut raw = ptr::null_mut();
        let mut tail = ptr::null();
        scope::take_refusal();
        // SAFETY: SQLite reads at most n bytes and copies the statement before returning.
        self.check(unsafe {
            rjs_sql_prepare_tail(self.raw, sql.as_ptr().cast(), n, &mut raw, &mut tail)
        })?;
        if raw.is_null() {
            return Err(Error::new(1, "Provide a non-empty SQL statement"));
        }
        let st = Statement {
            raw,
            db: self.clone(),
        };
        let consumed = (tail as usize).wrapping_sub(sql.as_ptr() as usize);
        let rest = sql
            .get(consumed..)
            .ok_or_else(|| Error::new(1, "Invalid SQL statement boundary"))?;
        Ok((st, rest))
    }
    pub fn prepare(self: &Rc<Self>, sql: &str) -> Result<Statement, Error> {
        self.prepare_next(sql).map(|(st, _)| st)
    }
}
impl Statement {
    fn bind_chars(
        &self,
        index: i32,
        chars: impl Iterator<Item = char> + Clone,
    ) -> Result<(), Error> {
        let n = chars.clone().map(|c| c.len_utf8() as u64).sum::<u64>();
        // SAFETY: the two passes traverse the same immutable slice. SQLite assumes
        // ownership of the exact-size UTF-8 allocation, including on failure.
        unsafe {
            let p = rjs_sql_malloc(n.max(1)).cast::<u8>();
            if p.is_null() {
                return Err(Error::new(7, "Cannot allocate SQLite text"));
            }
            let mut len = 0;
            for c in chars {
                let mut buf = [0; 4];
                let encoded = c.encode_utf8(&mut buf);
                if encoded.len() > n as usize - len {
                    rjs_sql_free(p.cast());
                    return Err(Error::new(21, "Inconsistent SQLite text length"));
                }
                ptr::copy_nonoverlapping(encoded.as_ptr(), p.add(len), encoded.len());
                len += encoded.len();
            }
            self.db.check(rjs_sql_bind_text64(
                self.raw,
                index,
                p.cast(),
                len as u64,
                rjs_sql_free,
            ))
        }
    }
    pub fn bind(&self, index: i32, value: ValueRef<'_>) -> Result<(), Error> {
        // SAFETY: SQLite consumes the allocation even on a failed bind. Allocate one byte
        // for an empty value to distinguish it from SQL NULL.
        unsafe {
            let rc = match value {
                ValueRef::Latin1(b) => {
                    if b.is_ascii() {
                        // SAFETY: all bytes were checked to be ASCII.
                        return self.bind(index, ValueRef::Text(std::str::from_utf8_unchecked(b)));
                    }
                    return self.bind_chars(index, b.iter().copied().map(char::from));
                }
                ValueRef::Utf16(units) => {
                    return self.bind_chars(
                        index,
                        char::decode_utf16(units.iter().copied())
                            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)),
                    )
                }
                ValueRef::Null => rjs_sql_bind_null(self.raw, index),
                ValueRef::Integer(n) => rjs_sql_bind_i64(self.raw, index, n),
                ValueRef::Real(n) => rjs_sql_bind_f64(self.raw, index, n),
                ValueRef::Text(_) | ValueRef::Blob(_) => {
                    let b = match value {
                        ValueRef::Text(s) => s.as_bytes(),
                        ValueRef::Blob(b) => b,
                        _ => unreachable!(),
                    };
                    let n = b.len() as u64;
                    let p = rjs_sql_malloc(n.max(1));
                    if p.is_null() {
                        return Err(Error::new(7, "Cannot allocate SQLite parameter"));
                    }
                    ptr::copy_nonoverlapping(b.as_ptr(), p.cast(), b.len());
                    if matches!(value, ValueRef::Text(_)) {
                        rjs_sql_bind_text64(self.raw, index, p.cast(), n, rjs_sql_free)
                    } else {
                        rjs_sql_bind_blob64(self.raw, index, p, n, rjs_sql_free)
                    }
                }
            };
            self.db.check(rc)
        }
    }
    pub fn reset(&self) {
        // SAFETY: reset reports the preceding step error, already returned by step.
        unsafe {
            rjs_sql_reset(self.raw);
        }
    }
    pub fn clear(&self) {
        self.reset();
        // SAFETY: reset left the statement idle.
        unsafe {
            rjs_sql_clear_bindings(self.raw);
        }
    }
    pub fn step(&self) -> Result<bool, Error> {
        scope::take_refusal();
        // SAFETY: the retained connection keeps this statement live during all callbacks.
        let rc = unsafe { rjs_sql_step(self.raw) };
        match rc {
            100 => Ok(true),
            101 => Ok(false),
            _ => {
                self.db.check(rc)?;
                Ok(false)
            }
        }
    }
    pub fn params_count(&self) -> i32 {
        // SAFETY: the statement has not been finalized.
        unsafe { rjs_sql_bind_parameter_count(self.raw) }
    }
    pub fn parameter_name(&self, i: i32) -> Option<String> {
        // SAFETY: copy the parameter name before any reset.
        unsafe { text(rjs_sql_bind_parameter_name(self.raw, i)) }
    }
    pub fn column_count(&self) -> i32 {
        // SAFETY: the statement has not been finalized.
        unsafe { rjs_sql_column_count(self.raw) }
    }
    pub fn column_name(&self, i: i32) -> String {
        // SAFETY: SQLite returns null for an invalid index.
        unsafe { text(rjs_sql_column_name(self.raw, i)) }.unwrap_or_default()
    }
    pub fn declared_type(&self, i: i32) -> Option<String> {
        // SAFETY: copy the nullable name immediately.
        unsafe { text(rjs_sql_column_decltype(self.raw, i)) }
    }
    pub fn column_type(&self, i: i32) -> i32 {
        // SAFETY: SQLite returns SQLITE_NULL for missing columns.
        unsafe { rjs_sql_column_type(self.raw, i) }
    }
    pub fn column(&self, i: i32) -> Value {
        // SAFETY: copy each SQLite-owned value before another step or conversion.
        unsafe {
            match self.column_type(i) {
                1 => Value::Integer(rjs_sql_column_i64(self.raw, i)),
                2 => Value::Real(rjs_sql_column_f64(self.raw, i)),
                3 => Value::Text(
                    String::from_utf8_lossy(&bytes(
                        rjs_sql_column_text(self.raw, i),
                        rjs_sql_column_bytes(self.raw, i),
                    ))
                    .into_owned(),
                ),
                4 => Value::Blob(bytes(
                    rjs_sql_column_blob(self.raw, i).cast(),
                    rjs_sql_column_bytes(self.raw, i),
                )),
                _ => Value::Null,
            }
        }
    }
    pub fn readonly(&self) -> bool {
        // SAFETY: the statement has not been finalized.
        unsafe { rjs_sql_stmt_readonly(self.raw) != 0 }
    }
    pub fn expanded_sql(&self) -> String {
        // SAFETY: the expanded text belongs to the caller until sqlite3_free.
        unsafe {
            let p = rjs_sql_expanded_sql(self.raw);
            let result = text(p).unwrap_or_default();
            rjs_sql_free(p.cast());
            result
        }
    }
}
impl Drop for Statement {
    fn drop(&mut self) {
        // SAFETY: the sole owner finalizes before releasing the connection.
        unsafe {
            rjs_sql_finalize(self.raw);
        }
    }
}
