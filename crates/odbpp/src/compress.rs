//! Decoder for UNIX `compress` (`.Z`) streams, which ODB++ uses for large
//! files.

/// Decompress a `.Z` stream: LZW with codes growing from 9 bits up to the
/// stream's maximum, and optional block mode, where code 256 clears the table.
pub(crate) fn decompress(data: &[u8]) -> Result<Vec<u8>, String> {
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
    let mut out = Vec::with_capacity(body.len() * 3);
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
            free_entry = 256;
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
        out.extend(stack.iter().rev());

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
    let mut value = 0u32;
    for offset in 0..3 {
        if let Some(&b) = data.get(byte + offset) {
            value |= u32::from(b) << (8 * offset);
        }
    }
    (value >> (pos % 8)) & ((1 << n_bits) - 1)
}
