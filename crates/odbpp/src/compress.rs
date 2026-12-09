//! Decoder for UNIX `compress` (`.Z`) streams, which ODB++ uses for large
//! files.

/// Decompress a `.Z` stream: LZW with codes growing from 9 bits up to the
/// stream's maximum, and optional block mode, where code 256 clears the table.
pub(crate) fn decompress(data: &[u8], max_bytes: usize) -> Result<Vec<u8>, String> {
    if data.len() < 3 || data[0] != 0x1f || data[1] != 0x9d {
        return Err("not a UNIX compress stream".into());
    }
    let max_bits = u32::from(data[2] & 0x1f);
    let block_mode = data[2] & 0x80 != 0;
    if !(9..=16).contains(&max_bits) {
        return Err(format!("unsupported maximum code width {max_bits}"));
    }
    let body = &data[3..];
    let total_bits = body.len() * 8;
    let table_size = 1usize << max_bits;
    let mut prefix = vec![0u16; table_size];
    let mut suffix: Vec<u8> = (0..table_size).map(|code| code as u8).collect();

    let mut n_bits = 9u32;
    let mut max_code = (1u32 << n_bits) - 1;
    let mut free_entry = if block_mode { 257 } else { 256 };
    let mut pos = 0usize;
    let mut group_start = 0usize;
    let mut previous: Option<u32> = None;
    let mut last_byte = 0u8;
    let mut out = Vec::with_capacity(body.len().saturating_mul(3).min(max_bytes));
    let mut stack = Vec::new();

    loop {
        if free_entry > max_code && n_bits < max_bits {
            // The original implementation read codes in groups of eight, so a
            // width change skips the rest of the current group.
            align(&mut pos, group_start, n_bits);
            n_bits += 1;
            max_code = if n_bits == max_bits {
                table_size as u32
            } else {
                (1 << n_bits) - 1
            };
            group_start = pos;
        }
        if pos + n_bits as usize > total_bits {
            break;
        }
        let code = read_bits(body, pos, n_bits);
        pos += n_bits as usize;

        if block_mode && code == 256 {
            align(&mut pos, group_start, n_bits);
            n_bits = 9;
            max_code = (1 << n_bits) - 1;
            free_entry = 257;
            previous = None;
            group_start = pos;
            continue;
        }

        stack.clear();
        let mut current = code;
        if current >= free_entry {
            match previous {
                Some(previous) if current == free_entry => {
                    stack.push(last_byte);
                    current = previous;
                }
                _ => return Err(format!("invalid code {code} at bit {pos}")),
            }
        }
        while current >= 256 {
            stack.push(suffix[current as usize]);
            current = u32::from(prefix[current as usize]);
        }
        last_byte = current as u8;
        stack.push(last_byte);
        if out.len().saturating_add(stack.len()) > max_bytes {
            return Err(format!("decompressed size exceeds {max_bytes} bytes"));
        }
        stack.reverse();
        out.extend_from_slice(&stack);

        if let Some(previous) = previous
            && (free_entry as usize) < table_size
        {
            prefix[free_entry as usize] = previous as u16;
            suffix[free_entry as usize] = last_byte;
            free_entry += 1;
        }
        previous = Some(code);
    }
    Ok(out)
}

fn align(pos: &mut usize, group_start: usize, n_bits: u32) {
    let group = n_bits as usize * 8;
    let used = (*pos - group_start) % group;
    if used != 0 {
        *pos += group - used;
    }
}

fn read_bits(data: &[u8], pos: usize, n_bits: u32) -> u32 {
    let byte = pos / 8;
    let value = if let Some(chunk) = data.get(byte..byte + 4) {
        u32::from_le_bytes(chunk.try_into().unwrap())
    } else {
        let mut buf = [0u8; 4];
        let rem = data.len() - byte;
        buf[..rem].copy_from_slice(&data[byte..]);
        u32::from_le_bytes(buf)
    };
    (value >> (pos % 8)) & ((1 << n_bits) - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack_codes(codes: &[(u32, u32)], max_bits: u8, block_mode: bool) -> Vec<u8> {
        let mut out = vec![0x1f, 0x9d, max_bits | if block_mode { 0x80 } else { 0 }];
        let mut bit_pos = 0usize;
        for &(code, width) in codes {
            for b in 0..width as usize {
                let idx = 3 + (bit_pos + b) / 8;
                if idx >= out.len() {
                    out.push(0);
                }
                if (code >> b) & 1 != 0 {
                    out[idx] |= 1 << ((bit_pos + b) % 8);
                }
            }
            bit_pos += width as usize;
        }
        out
    }

    #[test]
    fn clear_code_at_start_resets_free_entry_to_257() {
        // CLEAR (256) immediately followed by 8-code group padding, then "ABA".
        let mut codes = vec![(256, 9)];
        codes.extend(std::iter::repeat_n((0, 9), 7));
        codes.extend([(u32::from(b'A'), 9), (u32::from(b'B'), 9), (257, 9)]);
        let stream = pack_codes(&codes, 16, true);
        assert_eq!(decompress(&stream, 1024).unwrap(), b"ABAB");
    }

    #[test]
    fn lzw_bomb_hits_size_limit_without_oom() {
        // Repeatedly extend a single-byte run: code 257 = "AA", 258 = "AAA", ...
        let mut codes = vec![(u32::from(b'A'), 9)];
        for code in 257u32..512 {
            codes.push((code, 9));
        }
        let stream = pack_codes(&codes, 16, true);
        let err = decompress(&stream, 1024).unwrap_err();
        assert!(err.contains("exceeds 1024 bytes"), "{err}");
    }
}
