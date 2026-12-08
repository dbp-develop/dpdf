//! Minimal zip reader for Office Open XML packages (local-file headers only, no zip64).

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
    let mut out = Vec::new();
    let mut total = 0usize;
    let mut i = 0usize;
    while i.saturating_add(30) <= bytes.len() && out.len() < MAX_ENTRIES && total < MAX_TOTAL {
        if bytes.get(i..i + 4) != Some(&[0x50, 0x4b, 0x03, 0x04]) {
            break;
        }
        let method = u16_le(bytes, i + 8);
        let comp = u32_le(bytes, i + 18) as usize;
        let uncomp = u32_le(bytes, i + 22) as usize;
        let name_len = u16_le(bytes, i + 26) as usize;
        let extra_len = u16_le(bytes, i + 28) as usize;
        let name_at = i.saturating_add(30);
        let data_at = name_at.saturating_add(name_len).saturating_add(extra_len);
        let data_end = data_at.saturating_add(comp);
        if name_at > bytes.len() || data_end > bytes.len() || name_len > 1_024 {
            break;
        }
        let Some(name_bytes) = bytes.get(name_at..name_at + name_len) else {
            break;
        };
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        let next = data_end;
        // Skip directories and hostile sizes.
        if name.ends_with('/') || uncomp == 0 || uncomp > MAX_ENTRY || total.saturating_add(uncomp) > MAX_TOTAL {
            i = next;
            continue;
        }
        let Some(body) = bytes.get(data_at..data_end) else {
            break;
        };
        let data = match method {
            0 => body.to_vec(),
            8 => {
                let mut v = Vec::new();
                let mut dec = DeflateDecoder::new(body);
                // Bound the inflate: stop once we have more than the declared size (or the cap).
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
                    i = next;
                    continue;
                }
                v
            }
            _ => {
                i = next;
                continue;
            }
        };
        total = total.saturating_add(data.len());
        out.push(Entry { name, data });
        i = next;
    }
    out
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

    fn store_zip(name: &str, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let crc = {
            let mut c = 0xFFFF_FFFFu32;
            for b in data {
                c ^= u32::from(*b);
                for _ in 0..8 {
                    c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
                }
            }
            c ^ 0xFFFF_FFFF
        };
        // Local header (store).
        out.extend(0x0403_4b50u32.to_le_bytes());
        out.extend(20u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u16.to_le_bytes()); // method store
        out.extend([0, 0, 0x21, 0]);
        out.extend(crc.to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(name.as_bytes());
        out.extend(data);
        // Central directory + EOCD.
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

    #[test]
    fn reads_a_stored_entry() {
        let entries = read_zip(&store_zip("a.txt", b"hello"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[0].data, b"hello");
    }

    #[test]
    fn broken_and_empty_archives_yield_nothing() {
        assert!(read_zip(b"").is_empty());
        assert!(read_zip(b"PK\x03\x04").is_empty());
        assert!(read_zip(b"not a zip").is_empty());
    }
}
