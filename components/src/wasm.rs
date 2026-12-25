//! The one thing read from inside a `.wasm`: its build id.

/// The contents of `wasm`'s `build_id` section, which the linker writes and
/// stripping keeps, so a component and its symbols have the same one. `None`
/// when there's none, or when this isn't a well-formed module.
pub fn build_id(wasm: &[u8]) -> Option<&[u8]> {
    let mut rest = wasm.strip_prefix(b"\0asm\x01\0\0\0")?;
    while let Some((&id, after)) = rest.split_first() {
        let (section, next) = sized(after)?;
        if id == 0 {
            let (name, contents) = sized(section)?;
            if name == b"build_id" {
                return (!contents.is_empty()).then_some(contents);
            }
        }
        rest = next;
    }
    None
}

/// Splits off a length and that many bytes.
fn sized(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut length = 0u32;
    for (i, &byte) in bytes.iter().enumerate().take(5) {
        length |= u32::from(byte & 0x7f).checked_shl(7 * i as u32)?;
        if byte & 0x80 == 0 {
            return bytes[i + 1..].split_at_checked(length as usize);
        }
    }
    None
}
