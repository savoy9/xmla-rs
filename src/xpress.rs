//! Decompression of the `xpress` encoding, written from the pseudocode in [MS-SSAS] 3.2.5.

use crate::Error;
use std::io::{self, Read};

/// Far above the 64 KB blocks the engine sends, and small enough to allocate safely.
const MAX_BLOCK: usize = 1 << 24;

/// Decompresses one block at a time, so a long reply can be read while it arrives.
pub(crate) struct XpressReader<R> {
    inner: R,
    block: Vec<u8>,
    pos: usize,
}

impl<R: Read> XpressReader<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self {
            inner,
            block: Vec::new(),
            pos: 0,
        }
    }

    /// Returns false at the end of the input.
    fn next_block(&mut self) -> io::Result<bool> {
        let mut header = [0; 8];
        if self.inner.read(&mut header[..1])? == 0 {
            return Ok(false);
        }
        self.inner.read_exact(&mut header[1..])?;
        let size = |at: usize| {
            u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
                as usize
        };
        let (original, compressed) = (size(0), size(4));
        if original > MAX_BLOCK || compressed > original {
            return Err(bad("implausible block size"));
        }
        let mut data = vec![0; compressed];
        self.inner.read_exact(&mut data)?;
        self.block = if original == compressed {
            data
        } else {
            expand(&data, original)?
        };
        self.pos = 0;
        Ok(true)
    }
}

impl<R: Read> Read for XpressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.pos == self.block.len() {
            if !self.next_block()? {
                return Ok(0);
            }
        }
        let n = (&self.block[self.pos..]).read(buf)?;
        self.pos += n;
        Ok(n)
    }
}

fn bad(why: &str) -> io::Error {
    Error::Protocol(format!("xpress: {why}")).into()
}

fn expand(data: &[u8], original: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(original);
    let mut input = Input(data);
    let mut flags = 0;
    let mut flag_count = 0;
    let mut spare_nibble = None;
    while out.len() < original {
        if flag_count == 0 {
            flags = u32::from_le_bytes(input.take()?);
            flag_count = 32;
        }
        flag_count -= 1;
        if flags & (1 << flag_count) == 0 {
            out.push(input.byte()?);
            continue;
        }
        let pair = u16::from_le_bytes(input.take()?);
        let offset = usize::from(pair >> 3) + 1;
        let mut len = usize::from(pair & 7);
        if len == 7 {
            // Two long matches share one byte, a nibble each.
            let nibble = match spare_nibble.take() {
                Some(high) => high,
                None => {
                    let b = input.byte()?;
                    spare_nibble = Some(b >> 4);
                    b & 15
                }
            };
            len += usize::from(nibble);
            if nibble == 15 {
                let b = input.byte()?;
                len = if b == 255 {
                    // The wide form holds the whole length, so it replaces what was added so far.
                    let wide = usize::from(u16::from_le_bytes(input.take()?));
                    if wide < 22 {
                        return Err(bad("bad match length"));
                    }
                    wide
                } else {
                    len + usize::from(b)
                };
            }
        }
        len += 3;
        if offset > out.len() || out.len() + len > original {
            return Err(bad("match outside the block"));
        }
        for _ in 0..len {
            out.push(out[out.len() - offset]);
        }
    }
    Ok(out)
}

struct Input<'a>(&'a [u8]);

impl Input<'_> {
    fn take<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let (head, rest) = self
            .0
            .split_first_chunk()
            .ok_or_else(|| bad("block ended early"))?;
        self.0 = rest;
        Ok(*head)
    }

    fn byte(&mut self) -> io::Result<u8> {
        self.take::<1>().map(|b| b[0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(original: usize, data: &[u8]) -> Vec<u8> {
        let mut b = (original as u32).to_le_bytes().to_vec();
        b.extend((data.len() as u32).to_le_bytes());
        b.extend(data);
        b
    }

    fn read(input: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        XpressReader::new(input).read_to_end(&mut out)?;
        Ok(out)
    }

    /// One literal `a` followed by a single match at offset 1.
    fn run(match_bytes: &[u8]) -> Vec<u8> {
        let mut data = 0x4000_0000_u32.to_le_bytes().to_vec();
        data.push(b'a');
        data.extend(match_bytes);
        data
    }

    #[test]
    fn every_match_length_form() {
        // Short form, nibble, extra byte, wide form.
        for (bytes, len) in [
            (&[4, 0][..], 7),
            (&[7, 0, 2], 12),
            (&[7, 0, 15, 10], 35),
            (&[7, 0, 15, 255, 0x2c, 0x01], 303),
        ] {
            assert_eq!(
                read(&block(1 + len, &run(bytes))).unwrap(),
                vec![b'a'; 1 + len],
                "{len}"
            );
        }
    }

    #[test]
    fn long_matches_share_a_nibble_byte() {
        let mut data = 0x6000_0000_u32.to_le_bytes().to_vec();
        data.extend([b'a', 7, 0, 0x31, 7, 0]);
        assert_eq!(read(&block(25, &data)).unwrap(), vec![b'a'; 1 + 11 + 13]);
    }

    #[test]
    fn stored_and_compressed_blocks_mix() {
        let mut input = block(3, b"xyz");
        input.extend(block(8, &run(&[4, 0])));
        assert_eq!(read(&input).unwrap(), b"xyzaaaaaaaa");
    }

    #[test]
    fn damaged_input_is_an_error() {
        let good = block(8, &run(&[4, 0]));
        for cut in [1, 5, 8, 12, good.len() - 1] {
            assert!(read(&good[..cut]).is_err(), "cut at {cut}");
        }
        assert!(
            read(&block(8, &run(&[12, 0]))).is_err(),
            "match before the block"
        );
        assert!(
            read(&block(10, &run(&[7, 0, 2]))).is_err(),
            "match past the block"
        );
    }
}
