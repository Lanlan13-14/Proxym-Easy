//! Minimal BLAKE3 keyed/derive-key implementation.
//!
//! Xray derives VLESS keys with `blake3.DeriveKey(string(ctx), key)`, where
//! `ctx` is arbitrary bytes (an IV or a public key), not necessarily UTF-8.
//! The stable Rust `blake3` crate only accepts string contexts, so this module
//! implements the exact keyed and derive-key modes needed by that call.

const IV: [u32; 8] = [
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
];
const MSG_SCHEDULE: [[usize; 16]; 7] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8],
    [3, 4, 10, 12, 13, 2, 7, 14, 6, 5, 9, 0, 11, 15, 8, 1],
    [10, 7, 12, 9, 14, 3, 13, 15, 4, 0, 11, 2, 5, 8, 1, 6],
    [12, 13, 9, 11, 15, 10, 14, 8, 7, 2, 5, 3, 0, 1, 6, 4],
    [9, 14, 11, 5, 8, 12, 15, 1, 13, 3, 0, 10, 2, 6, 4, 7],
    [11, 15, 5, 0, 1, 9, 8, 6, 14, 10, 2, 12, 3, 4, 7, 13],
];

pub fn derive_key(context: &[u8], key_material: &[u8]) -> [u32; 8] {
    let context_key = hash(context, &IV, 0, true);
    hash(key_material, &context_key, 0, false)
}

fn hash(input: &[u8], key: &[u32; 8], _flags_base: u32, context: bool) -> [u32; 8] {
    const CHUNK: usize = 1024;
    const BLOCK: usize = 64;
    let derive = if context { 1 << 5 } else { 1 << 6 };
    if input.len() <= CHUNK {
        let mut chaining = *key;
        let mut offset = 0usize;
        while offset < input.len().saturating_sub(BLOCK) {
            let mut block = [0u8; BLOCK];
            block.copy_from_slice(&input[offset..offset + BLOCK]);
            chaining = compress(&chaining, &words(&block), 0, BLOCK as u32, derive);
            offset += BLOCK;
        }
        let mut block = [0u8; BLOCK];
        let rest = &input[offset..];
        block[..rest.len()].copy_from_slice(rest);
        return compress(
            &chaining,
            &words(&block),
            0,
            rest.len() as u32,
            derive | (1 << 0) | (1 << 1) | (1 << 3),
        );
    }
    let mut chunks = Vec::new();
    for (index, chunk) in input.chunks(CHUNK).enumerate() {
        let counter = index as u64;
        let end = (index + 1) * CHUNK >= input.len();
        chunks.push(chunk_hash(chunk, key, counter, derive, end));
    }
    parent_tree(&chunks, key, derive)
}

fn chunk_hash(
    chunk: &[u8],
    key: &[u32; 8],
    counter: u64,
    derive: u32,
    last_chunk: bool,
) -> [u32; 8] {
    let mut chaining = *key;
    let mut offset = 0usize;
    let start = 1 << 0;
    while offset + 64 < chunk.len() {
        let mut block = [0u8; 64];
        block.copy_from_slice(&chunk[offset..offset + 64]);
        let flags = derive | if offset == 0 { start } else { 0 };
        chaining = compress(&chaining, &words(&block), counter, 64, flags);
        offset += 64;
    }
    let mut block = [0u8; 64];
    let rest = &chunk[offset..];
    block[..rest.len()].copy_from_slice(rest);
    let mut flags = derive | (1 << 1);
    if offset == 0 {
        flags |= start;
    }
    if last_chunk {
        flags |= 1 << 3;
    }
    compress(&chaining, &words(&block), counter, rest.len() as u32, flags)
}

fn parent_tree(children: &[[u32; 8]], key: &[u32; 8], derive: u32) -> [u32; 8] {
    if children.len() == 1 {
        return children[0];
    }
    let mut parents = Vec::new();
    for pair in children.chunks(2) {
        if pair.len() == 2 {
            let mut message = [0u32; 16];
            message[..8].copy_from_slice(&pair[0]);
            message[8..].copy_from_slice(&pair[1]);
            let last = parents.len() + 1 == children.chunks(2).len() && children.len() % 2 == 0;
            let flags = derive
                | (1 << 2)
                | if last && children.len() <= 2 {
                    1 << 3
                } else {
                    0
                };
            parents.push(compress(key, &message, 0, 64, flags));
        } else {
            parents.push(pair[0]);
        }
    }
    parent_tree(&parents, key, derive)
}

fn compress(
    chaining: &[u32; 8],
    message: &[u32; 16],
    counter: u64,
    len: u32,
    flags: u32,
) -> [u32; 8] {
    let mut state = [0u32; 16];
    state[..8].copy_from_slice(chaining);
    state[8..12].copy_from_slice(&IV[..4]);
    state[12] = counter as u32;
    state[13] = (counter >> 32) as u32;
    state[14] = len;
    state[15] = flags;
    for s in MSG_SCHEDULE {
        g(&mut state, 0, 4, 8, 12, message[s[0]], message[s[1]]);
        g(&mut state, 1, 5, 9, 13, message[s[2]], message[s[3]]);
        g(&mut state, 2, 6, 10, 14, message[s[4]], message[s[5]]);
        g(&mut state, 3, 7, 11, 15, message[s[6]], message[s[7]]);
        g(&mut state, 0, 5, 10, 15, message[s[8]], message[s[9]]);
        g(&mut state, 1, 6, 11, 12, message[s[10]], message[s[11]]);
        g(&mut state, 2, 7, 8, 13, message[s[12]], message[s[13]]);
        g(&mut state, 3, 4, 9, 14, message[s[14]], message[s[15]]);
    }
    let mut out = [0u32; 8];
    for i in 0..8 {
        out[i] = state[i] ^ state[i + 8];
    }
    out
}

fn g(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, x: u32, y: u32) {
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(x);
    state[d] = (state[d] ^ state[a]).rotate_right(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(12);
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(y);
    state[d] = (state[d] ^ state[a]).rotate_right(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(7);
}

fn words(block: &[u8; 64]) -> [u32; 16] {
    let mut out = [0u32; 16];
    for (index, chunk) in block.chunks_exact(4).enumerate() {
        out[index] = u32::from_le_bytes(chunk.try_into().unwrap());
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn matches_reference_vectors() {
        let words = super::derive_key(b"VLESS", b"example key material");
        let mut bytes = [0u8; 32];
        for (index, word) in words.iter().enumerate() {
            bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        assert_eq!(bytes, blake3::derive_key("VLESS", b"example key material"));
        assert_eq!(super::derive_key(&[0, 1, 255], b"binary context").len(), 8);
    }
}
