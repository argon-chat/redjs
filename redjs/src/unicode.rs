//! Bulk conversion through WebKit's copy of simdutf.

use crate::glue;
use std::mem::MaybeUninit;
use std::sync::Arc;

pub fn from_utf8(bytes: &[u8]) -> Option<&str> {
    // SAFETY: the validator reads exactly this slice and accepts only UTF-8.
    unsafe {
        glue::rjs_validate_utf8(bytes.as_ptr(), bytes.len())
            .then(|| std::str::from_utf8_unchecked(bytes))
    }
}

fn utf16_len(text: &str) -> usize {
    // SAFETY: the input is valid UTF-8.
    unsafe { glue::rjs_utf16_length(text.as_ptr(), text.len()) }
}

unsafe fn transcode(text: &str, dst: &mut [MaybeUninit<u16>]) {
    // SAFETY: both callers reserve utf16_len(text) units.
    let written =
        unsafe { glue::rjs_utf8_to_utf16(text.as_ptr(), text.len(), dst.as_mut_ptr().cast()) };
    assert_eq!(written, dst.len());
}

pub fn to_utf16(text: &str) -> Arc<[u16]> {
    let mut units = Arc::<[u16]>::new_uninit_slice(utf16_len(text));
    // SAFETY: transcode fills the exact allocation before it becomes shared.
    unsafe {
        transcode(text, Arc::get_mut(&mut units).unwrap());
        units.assume_init()
    }
}

pub fn append_utf16(out: &mut Vec<u16>, text: &str) {
    let n = utf16_len(text);
    out.reserve(n);
    // SAFETY: transcode fills the next n units before set_len exposes them.
    unsafe {
        transcode(text, &mut out.spare_capacity_mut()[..n]);
        out.set_len(out.len() + n);
    }
}

/// Return None for unpaired surrogates.
pub fn to_utf8<'a>(units: &[u16], buf: &'a mut Vec<u8>) -> Option<&'a str> {
    buf.clear();
    buf.reserve(units.len().checked_mul(3)?);
    // SAFETY: the validating converter writes at most three bytes per unit.
    unsafe {
        let n = glue::rjs_utf16_to_utf8(units.as_ptr(), units.len(), buf.as_mut_ptr());
        if n == 0 && !units.is_empty() {
            return None;
        }
        buf.set_len(n);
        Some(std::str::from_utf8_unchecked(buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_conversions_check_both_encodings() {
        let text = "é漢😀\0\u{fffe}\u{ffff}".repeat(8192);
        let units = to_utf16(&text);
        assert!(units.iter().copied().eq(text.encode_utf16()));
        let mut out = vec![0xd800];
        append_utf16(&mut out, &text);
        assert_eq!(&out[1..], units.as_ref());
        let mut buf = Vec::new();
        assert_eq!(to_utf8(&out, &mut buf), None);
        assert_eq!(to_utf8(&units, &mut buf), Some(text.as_str()));
        assert_eq!(from_utf8(&[0xed, 0xa0, 0x80]), None);
        assert_eq!(from_utf8(text.as_bytes()), Some(text.as_str()));
        assert_eq!(to_utf8(&[], &mut buf), Some(""));
        assert!(to_utf16("").is_empty());
    }
}
