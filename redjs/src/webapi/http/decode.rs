//! `Content-Encoding`, decoded as the body arrives.

use flate2::{Crc, Decompress, FlushDecompress, Status};

use super::super::compression::GzHeader;
use super::HttpError;

/// The most one [`Decoder::step`] puts out.
const STEP: usize = 64 * 1024;

pub(crate) struct Decoder {
    coding: Coding,
    started: bool,
}

enum Coding {
    Identity,
    Gzip {
        header: GzHeader,
        inflate: Inflate,
        crc: Crc,
        trailer: Vec<u8>,
    },
    Deflate(Deflate),
    /// One this client does not advertise, and why it is refused. An answer without a body may name
    /// it all the same.
    Refused(String),
}

enum Deflate {
    /// Fewer than the two bytes that tell a zlib header from raw deflate, which some servers send
    /// under the same name.
    Unknown(Vec<u8>),
    Known {
        head: Vec<u8>,
        inflate: Inflate,
    },
}

struct Inflate {
    codec: Box<Decompress>,
    ended: bool,
}

impl Inflate {
    fn new(zlib: bool) -> Self {
        Self {
            codec: Box::new(Decompress::new(zlib)),
            ended: false,
        }
    }

    /// Fills `out` up to its capacity. True when there may be more without further input.
    fn step(&mut self, input: &mut &[u8], out: &mut Vec<u8>) -> Result<bool, String> {
        if self.ended {
            return Ok(false);
        }
        let (read, made) = (self.codec.total_in(), self.codec.total_out());
        let status = self
            .codec
            .decompress_vec(input, out, FlushDecompress::None)
            .map_err(|e| e.to_string())?;
        let read = (self.codec.total_in() - read) as usize;
        let made = self.codec.total_out() - made;
        *input = &input[read..];
        if status == Status::StreamEnd {
            self.ended = true;
            return Ok(false);
        }
        if read == 0 && made == 0 && !input.is_empty() {
            return Err("the compressed data is corrupt".into());
        }
        Ok(made > 0 || !input.is_empty())
    }
}

impl Decoder {
    pub(crate) fn new(encoding: Option<&str>) -> Self {
        let encoding = encoding.unwrap_or_default().trim().to_ascii_lowercase();
        let coding = match encoding.as_str() {
            "" | "identity" => Coding::Identity,
            "gzip" | "x-gzip" => Coding::Gzip {
                header: GzHeader::default(),
                inflate: Inflate::new(false),
                crc: Crc::new(),
                trailer: Vec::new(),
            },
            "deflate" => Coding::Deflate(Deflate::Unknown(Vec::new())),
            list if list.contains(',') => Coding::Refused(format!(
                "stacked Content-Encoding is not supported: {list:?}"
            )),
            other => Coding::Refused(format!("unsupported Content-Encoding: {other:?}")),
        };
        Self {
            coding,
            started: false,
        }
    }

    pub(crate) fn is_identity(&self) -> bool {
        matches!(self.coding, Coding::Identity)
    }

    /// Appends decoded bytes to the empty `out`, at most [`STEP`] of them. True when another call
    /// may give more, input left or not.
    pub(crate) fn step(&mut self, input: &mut &[u8], out: &mut Vec<u8>) -> Result<bool, HttpError> {
        if let Coding::Refused(why) = &self.coding {
            return if input.is_empty() {
                Ok(false)
            } else {
                Err(HttpError::refused(why.clone()))
            };
        }
        self.started |= !input.is_empty();
        out.reserve(STEP);
        self.advance(input, out).map_err(failed)
    }

    fn advance(&mut self, input: &mut &[u8], out: &mut Vec<u8>) -> Result<bool, String> {
        match &mut self.coding {
            Coding::Identity => {
                let n = input.len().min(STEP);
                out.extend_from_slice(&input[..n]);
                *input = &input[n..];
                Ok(!input.is_empty())
            }
            Coding::Gzip {
                header,
                inflate,
                crc,
                trailer,
            } => {
                if !header.done() {
                    let n = header.feed(input)?;
                    *input = &input[n..];
                    if !header.done() {
                        return Ok(false);
                    }
                }
                let more = inflate.step(input, out)?;
                crc.update(out);
                if inflate.ended {
                    // What follows the first member is ignored, as browsers do.
                    let n = input.len().min(8 - trailer.len());
                    trailer.extend_from_slice(&input[..n]);
                    *input = &[];
                }
                Ok(more)
            }
            Coding::Deflate(state) => {
                if let Deflate::Unknown(head) = state {
                    let n = input.len().min(2 - head.len());
                    head.extend_from_slice(&input[..n]);
                    *input = &input[n..];
                    if head.len() < 2 {
                        return Ok(false);
                    }
                    *state = known(std::mem::take(head));
                }
                let Deflate::Known { head, inflate } = state else {
                    unreachable!()
                };
                if !head.is_empty() {
                    let mut rest = &head[..];
                    inflate.step(&mut rest, out)?;
                    let left = rest.len();
                    head.drain(..head.len() - left);
                    return Ok(true);
                }
                let more = inflate.step(input, out)?;
                if inflate.ended {
                    *input = &[];
                }
                Ok(more)
            }
            Coding::Refused(why) => Err(why.clone()),
        }
    }

    /// The input is over and every step was taken: an error unless the coded data was whole.
    pub(crate) fn finish(&self) -> Result<(), HttpError> {
        if !self.started {
            return Ok(());
        }
        let whole = match &self.coding {
            Coding::Identity | Coding::Refused(_) => true,
            Coding::Gzip {
                inflate,
                crc,
                trailer,
                ..
            } => {
                if inflate.ended && trailer.len() == 8 {
                    let word =
                        |at: usize| u32::from_le_bytes(trailer[at..at + 4].try_into().unwrap());
                    if word(0) != crc.sum() || word(4) != crc.amount() {
                        return Err(failed("the gzip checksum does not match".into()));
                    }
                    true
                } else {
                    false
                }
            }
            Coding::Deflate(Deflate::Known { inflate, .. }) => inflate.ended,
            Coding::Deflate(Deflate::Unknown(_)) => false,
        };
        if whole {
            Ok(())
        } else {
            Err(failed("the compressed data ends early".into()))
        }
    }
}

fn known(head: Vec<u8>) -> Deflate {
    let zlib = head[0] & 0x0f == 8
        && head[0] >> 4 <= 7
        && u16::from_be_bytes([head[0], head[1]]).is_multiple_of(31);
    Deflate::Known {
        head,
        inflate: Inflate::new(zlib),
    }
}

fn failed(why: String) -> HttpError {
    HttpError::protocol(format!("the response body failed to decode: {why}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn decode(coding: &str, wire: &[u8], piece: usize) -> Result<Vec<u8>, HttpError> {
        let mut decoder = Decoder::new(Some(coding));
        let (mut all, mut out) = (Vec::new(), Vec::new());
        for mut input in wire.chunks(piece.max(1)) {
            loop {
                out.clear();
                let more = decoder.step(&mut input, &mut out)?;
                assert!(out.len() <= 2 * STEP);
                all.extend_from_slice(&out);
                if !more {
                    break;
                }
            }
        }
        decoder.finish().map(|()| all)
    }

    fn plain() -> Vec<u8> {
        (0..400_000u32)
            .flat_map(|i| (i / 7).to_le_bytes())
            .collect()
    }

    fn gzip(plain: &[u8]) -> Vec<u8> {
        let mut e = flate2::GzBuilder::new()
            .filename("a.json")
            .write(Vec::new(), flate2::Compression::fast());
        e.write_all(plain).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn every_coding_decodes_however_the_input_is_cut() {
        let plain = plain();
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&plain).unwrap();
        let mut raw = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        raw.write_all(&plain).unwrap();
        for (coding, wire) in [
            ("GZIP", gzip(&plain)),
            ("deflate", z.finish().unwrap()),
            ("deflate", raw.finish().unwrap()),
            ("identity", plain.clone()),
        ] {
            for piece in [1, 7, 5000, usize::MAX] {
                assert!(
                    decode(coding, &wire, piece).unwrap() == plain,
                    "{coding} {piece}"
                );
            }
        }
    }

    #[test]
    fn a_cut_or_damaged_body_is_an_error() {
        let wire = gzip(&plain());
        for cut in [1, 5, wire.len() / 2, wire.len() - 9, wire.len() - 1] {
            assert!(decode("gzip", &wire[..cut], 4096).is_err(), "cut at {cut}");
        }
        let mut damaged = wire.clone();
        let crc = damaged.len() - 6;
        damaged[crc] ^= 1;
        assert!(decode("gzip", &damaged, 4096).is_err());
        assert!(decode("deflate", &[0x78], 1).is_err());
        assert!(decode("gzip", b"", 1).unwrap().is_empty());
        assert!(decode("br", b"", 1).unwrap().is_empty());
        assert!(decode("br", b"x", 1).is_err());
    }

    #[test]
    fn what_a_flushed_block_holds_is_out_before_the_next_one_arrives() {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(b"data: 1\n\n").unwrap();
        e.flush().unwrap();
        let (mut decoder, mut all, mut out) = (Decoder::new(Some("gzip")), Vec::new(), Vec::new());
        let mut input = &e.get_ref()[..];
        while decoder.step(&mut input, &mut out).unwrap() {
            all.append(&mut out);
        }
        all.append(&mut out);
        assert_eq!(all, b"data: 1\n\n");
    }
}
