use super::RuleSet;

pub(crate) fn parse_srs(bytes: &[u8]) -> Result<RuleSet, String> {
    use flate2::read::ZlibDecoder;
    use std::io::Read;
    if bytes.len() < 4 || &bytes[..3] != b"SRS" {
        return Err("invalid SRS magic".into());
    }
    let version = bytes[3];
    let decoder = ZlibDecoder::new(&bytes[4..]);
    let mut payload = Vec::new();
    decoder
        .take(super::max_decompressed() as u64 + 1)
        .read_to_end(&mut payload)
        .map_err(|e| format!("SRS zlib decode: {e}"))?;
    if payload.len() > super::max_decompressed() {
        return Err("SRS decompressed payload exceeds 256 MiB".into());
    }
    super::decode_srs(&payload, version)
}
