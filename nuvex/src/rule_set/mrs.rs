use super::RuleSet;

pub(crate) fn parse_mrs(bytes: &[u8]) -> Result<RuleSet, String> {
    use std::io::Read;
    if bytes.len() < 4 || bytes[0..4] != [0x28, 0xb5, 0x2f, 0xfd] {
        return Err("invalid MRS zstd frame".into());
    }
    let mut decoder = ruzstd::decoding::StreamingDecoder::new(std::io::Cursor::new(bytes))
        .map_err(|e| format!("MRS zstd header: {e}"))?;
    let mut payload = Vec::new();
    decoder
        .by_ref()
        .take(super::max_decompressed() as u64 + 1)
        .read_to_end(&mut payload)
        .map_err(|e| format!("MRS zstd decode: {e}"))?;
    if payload.len() > super::max_decompressed() {
        return Err("MRS decompressed payload exceeds 256 MiB".into());
    }
    super::decode_mrs(&payload)
}
