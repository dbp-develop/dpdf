//! Minimal zip reader for Office Open XML packages (no zip64, no encryption).
//!
//! Prefers the central directory so entries that use a data descriptor (general-purpose
//! bit 3; common in Word/Excel/PowerPoint/Google Docs exports) still inflate correctly.
//! Falls back to sequential local headers when no usable EOCD is present.

use flate2::read::DeflateDecoder;
use std::io::Read;

/// Cap on a single inflated entry and on the total of all entries we keep.
const MAX_ENTRY: usize = 64 << 20;
const MAX_TOTAL: usize = 128 << 20;
const MAX_ENTRIES: usize = 4_096;

/// One file from a zip archive.
pub struct Entry {
    pub name: String,
    pub data: Vec<u8>,
}

/// Read every regular file from `bytes`. Directories, zip64, encrypted and truncated
/// entries are skipped; a completely unreadable archive returns an empty list.
pub fn read_zip(bytes: &[u8]) -> Vec<Entry> {
    if let Some(entries) = read_zip_central(bytes)
        && !entries.is_empty()
    {
        return entries;
    }
    read_zip_local(bytes)
}

fn read_zip_central(bytes: &[u8]) -> Option<Vec<Entry>> {
    let eocd = find_eocd(bytes)?;
    let total = u16_le(bytes, eocd + 10) as usize;
    let central_size = u32_le(bytes, eocd + 12) as usize;
    let central_off = u32_le(bytes, eocd + 16) as usize;
    if total == 0 || total > MAX_ENTRIES || central_off >= bytes.len() {
        return None;
    }
    if central_off.saturating_add(central_size) > bytes.len() {
        return None;
    }
    let mut out = Vec::new();
    let mut total_bytes = 0usize;
    let mut at = central_off;
    for _ in 0..total {
        if at.saturating_add(46) > bytes.len() {
            break;
        }
        if bytes.get(at..at + 4) != Some(&[0x50, 0x4b, 0x01, 0x02]) {
            break;
        }
        let flags = u16_le(bytes, at + 8);
        let method = u16_le(bytes, at + 10);
        let comp = u32_le(bytes, at + 20) as usize;
        let uncomp = u32_le(bytes, at + 24) as usize;
        let name_len = u16_le(bytes, at + 28) as usize;
        let extra_len = u16_le(bytes, at + 30) as usize;
        let comment_len = u16_le(bytes, at + 32) as usize;
        let local_off = u32_le(bytes, at + 42) as usize;
        let name_at = at.saturating_add(46);
        let next_central = name_at.saturating_add(name_len).saturating_add(extra_len).saturating_add(comment_len);
        if name_at > bytes.len() || name_len > 1_024 || next_central > bytes.len() {
            break;
        }
        let Some(name_bytes) = bytes.get(name_at..name_at + name_len) else {
            break;
        };
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        at = next_central;
        // Bit 0 = encrypted. Central sizes are authoritative even when the local header used a
        // data descriptor (GP bit 3); zero central sizes mean we cannot recover the payload.
        if flags & 1 != 0 || comp == 0 || uncomp == 0 {
            continue;
        }
        if name.ends_with('/') || uncomp > MAX_ENTRY || total_bytes.saturating_add(uncomp) > MAX_TOTAL {
            continue;
        }
        let Some(data) = read_local_payload(bytes, local_off, method, comp, uncomp) else {
            continue;
        };
        total_bytes = total_bytes.saturating_add(data.len());
        out.push(Entry { name, data });
        if out.len() >= MAX_ENTRIES {
            break;
        }
    }
    Some(out)
}

fn read_local_payload(bytes: &[u8], local_off: usize, method: u16, comp: usize, uncomp: usize) -> Option<Vec<u8>> {
    if local_off.saturating_add(30) > bytes.len() {
        return None;
    }
    if bytes.get(local_off..local_off + 4) != Some(&[0x50, 0x4b, 0x03, 0x04]) {
        return None;
    }
    let name_len = u16_le(bytes, local_off + 26) as usize;
    let extra_len = u16_le(bytes, local_off + 28) as usize;
    let data_at = local_off.saturating_add(30).saturating_add(name_len).saturating_add(extra_len);
    let data_end = data_at.saturating_add(comp);
    if data_end > bytes.len() || name_len > 1_024 {
        return None;
    }
    let body = bytes.get(data_at..data_end)?;
    inflate_or_store(method, body, uncomp)
}

fn read_zip_local(bytes: &[u8]) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut total = 0usize;
    let mut i = 0usize;
    while i.saturating_add(30) <= bytes.len() && out.len() < MAX_ENTRIES && total < MAX_TOTAL {
        if bytes.get(i..i + 4) != Some(&[0x50, 0x4b, 0x03, 0x04]) {
            break;
        }
        let flags = u16_le(bytes, i + 6);
        let method = u16_le(bytes, i + 8);
        let mut comp = u32_le(bytes, i + 18) as usize;
        let mut uncomp = u32_le(bytes, i + 22) as usize;
        let name_len = u16_le(bytes, i + 26) as usize;
        let extra_len = u16_le(bytes, i + 28) as usize;
        let name_at = i.saturating_add(30);
        let data_at = name_at.saturating_add(name_len).saturating_add(extra_len);
        if name_at > bytes.len() || name_len > 1_024 || data_at > bytes.len() {
            break;
        }
        let Some(name_bytes) = bytes.get(name_at..name_at + name_len) else {
            break;
        };
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        // Data descriptor: sizes in the local header are zero; without the central directory we
        // cannot recover the payload safely — skip the entry (central path already preferred).
        if flags & (1 << 3) != 0 && (comp == 0 || uncomp == 0) {
            break;
        }
        if flags & 1 != 0 {
            let data_end = data_at.saturating_add(comp);
            i = data_end;
            continue;
        }
        let data_end = data_at.saturating_add(comp);
        if data_end > bytes.len() {
            break;
        }
        if name.ends_with('/') || uncomp == 0 || uncomp > MAX_ENTRY || total.saturating_add(uncomp) > MAX_TOTAL {
            i = data_end;
            let _ = (&mut comp, &mut uncomp);
            continue;
        }
        let Some(body) = bytes.get(data_at..data_end) else {
            break;
        };
        let Some(data) = inflate_or_store(method, body, uncomp) else {
            i = data_end;
            continue;
        };
        total = total.saturating_add(data.len());
        out.push(Entry { name, data });
        i = data_end;
    }
    out
}

fn inflate_or_store(method: u16, body: &[u8], uncomp: usize) -> Option<Vec<u8>> {
    match method {
        0 => {
            if body.len() != uncomp {
                return None;
            }
            Some(body.to_vec())
        }
        8 => {
            let mut v = Vec::new();
            let mut dec = DeflateDecoder::new(body);
            let mut buf = [0u8; 8_192];
            let mut ok = true;
            while v.len() < uncomp.min(MAX_ENTRY) {
                match dec.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let room = uncomp.min(MAX_ENTRY).saturating_sub(v.len());
                        v.extend_from_slice(&buf[..n.min(room)]);
                        if n > room {
                            ok = false;
                            break;
                        }
                    }
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok || v.len() != uncomp {
                return None;
            }
            Some(v)
        }
        _ => None,
    }
}

/// Locate the End of Central Directory record (last matching signature in the trailing window).
fn find_eocd(bytes: &[u8]) -> Option<usize> {
    const EOCD_MIN: usize = 22;
    if bytes.len() < EOCD_MIN {
        return None;
    }
    let window = (EOCD_MIN + 65_535).min(bytes.len());
    let start = bytes.len() - window;
    let mut i = bytes.len() - EOCD_MIN;
    loop {
        if bytes.get(i..i + 4) == Some(&[0x50, 0x4b, 0x05, 0x06]) {
            return Some(i);
        }
        if i == start {
            return None;
        }
        i -= 1;
    }
}

fn u16_le(b: &[u8], at: usize) -> u16 {
    b.get(at..at + 2).and_then(|s| <[u8; 2]>::try_from(s).ok()).map(u16::from_le_bytes).unwrap_or(0)
}

fn u32_le(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).and_then(|s| <[u8; 4]>::try_from(s).ok()).map(u32::from_le_bytes).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for b in data {
            c ^= u32::from(*b);
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        c ^ 0xFFFF_FFFF
    }

    fn store_zip(name: &str, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let crc = crc32(data);
        out.extend(0x0403_4b50u32.to_le_bytes());
        out.extend(20u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend([0, 0, 0x21, 0]);
        out.extend(crc.to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(name.as_bytes());
        out.extend(data);
        let start = out.len() as u32;
        out.extend(0x0201_4b50u32.to_le_bytes());
        out.extend(20u16.to_le_bytes());
        out.extend(20u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend([0, 0, 0x21, 0]);
        out.extend(crc.to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u32.to_le_bytes());
        out.extend(0u32.to_le_bytes());
        out.extend(name.as_bytes());
        let size = out.len() as u32 - start;
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0u8; 4]);
        out.extend(1u16.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(size.to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        let _ = out.write(&[]);
        out
    }

    /// Local header sizes zeroed with GP bit 3; real sizes live in the central directory.
    fn data_descriptor_zip(name: &str, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let crc = crc32(data);
        let local_off = 0u32;
        out.extend(0x0403_4b50u32.to_le_bytes());
        out.extend(20u16.to_le_bytes());
        out.extend(8u16.to_le_bytes()); // GP bit 3 = data descriptor
        out.extend(0u16.to_le_bytes()); // store
        out.extend([0, 0, 0x21, 0]);
        out.extend(0u32.to_le_bytes()); // crc zeroed
        out.extend(0u32.to_le_bytes()); // comp zeroed
        out.extend(0u32.to_le_bytes()); // uncomp zeroed
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(name.as_bytes());
        out.extend(data);
        // Data descriptor with signature.
        out.extend(0x0807_4b50u32.to_le_bytes());
        out.extend(crc.to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        let start = out.len() as u32;
        out.extend(0x0201_4b50u32.to_le_bytes());
        out.extend(20u16.to_le_bytes());
        out.extend(20u16.to_le_bytes());
        out.extend(8u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend([0, 0, 0x21, 0]);
        out.extend(crc.to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u32.to_le_bytes());
        out.extend(local_off.to_le_bytes());
        out.extend(name.as_bytes());
        let size = out.len() as u32 - start;
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0u8; 4]);
        out.extend(1u16.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(size.to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out
    }

    #[test]
    fn reads_a_stored_entry() {
        let entries = read_zip(&store_zip("a.txt", b"hello"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[0].data, b"hello");
    }

    #[test]
    fn reads_entries_that_use_a_data_descriptor() {
        let entries = read_zip(&data_descriptor_zip("word/document.xml", b"<w:document/>"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "word/document.xml");
        assert_eq!(entries[0].data, b"<w:document/>");
    }

    #[test]
    fn broken_and_empty_archives_yield_nothing() {
        assert!(read_zip(b"").is_empty());
        assert!(read_zip(b"PK\x03\x04").is_empty());
        assert!(read_zip(b"not a zip").is_empty());
    }
}
