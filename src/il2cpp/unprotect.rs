//! Detecting and undoing metadata protection: repeating-XOR (whole file or
//! head only), checked with entropy and printable-ratio heuristics.

use super::*;
use std::borrow::Cow;

pub(crate) fn note(p: &mut Option<String>, line: String) {
    *p = Some(
        p.take()
            .map_or(line.clone(), |old| format!("{old}; {line}")),
    );
    crate::note!("protected: {line}");
}

/// A whole-file single-byte- or short repeating-XOR'd metadata keeps its structure: the
/// magic and the version xor back to sane values. Anything stronger stays unreadable and
/// errors out. The known plaintext: the magic (4 bytes) pins key bytes 0..4, the version
/// (16..=130, upper bytes zero) pins the rest for keys up to 8 bytes — the common
/// protector scheme.
pub(crate) fn unprotect(md: &[u8]) -> (Cow<'static, [u8]>, Option<String>) {
    if u(md, 0, 4) == 0xFAB1_1BAF {
        return (Cow::Owned(md.to_vec()), None);
    }
    if let Some((key, dec)) = xor_whole_file(md, 1) {
        return (
            Cow::Owned(dec),
            Some(format!("metadata single-byte XOR key {:#04x}", key[0])),
        );
    }
    for len in 2..=8u8 {
        if let Some((key, dec)) = xor_whole_file(md, len) {
            return (
                Cow::Owned(dec),
                Some(format!(
                    "metadata repeating {}-byte XOR key {}",
                    key.len(),
                    key.iter().map(|b| format!("{b:02x}")).collect::<String>()
                )),
            );
        }
    }
    (Cow::Owned(md.to_vec()), None)
}

/// The decrypting repeating-XOR key of `len` bytes and the whole file under it, when
/// the known plaintext (magic + version + first-section offset) decodes to a sane header.
fn xor_head(md: &[u8], len: u8) -> Option<(Vec<u8>, Vec<u8>)> {
    const MAGIC: [u8; 4] = 0xFAB1_1BAF_u32.to_le_bytes();
    if md.len() < 32 {
        return None;
    }
    let mut keys: Vec<Vec<u8>> = Vec::new();
    if len <= 4 {
        // the magic alone determines the whole key
        keys.push((0..len as usize).map(|i| md[i] ^ MAGIC[i]).collect());
    } else {
        // bytes 4..8 are the version (16..=130, so upper 3 bytes zero): every candidate
        // version pins one more key byte, the rest come from the zero bytes
        for ver in 16..=130u32 {
            let vb = ver.to_le_bytes();
            let mut key: Vec<u8> = (0..4).map(|i| md[i] ^ MAGIC[i]).collect();
            for i in 4..len as usize {
                key.push(md[i] ^ vb[i - 4]);
            }
            keys.push(key);
        }
    }
    let dec_head = |key: &[u8]| -> bool {
        let head = md.len().min(32);
        let dec: Vec<u8> = md[..head]
            .iter()
            .zip(key.iter().cycle())
            .map(|(&b, &k)| b ^ k)
            .collect();
        u(&dec, 0, 4) == 0xFAB1_1BAF
            && (16..=130).contains(&(u(&dec, 4, 4) as u32))
            && (64..4096).contains(&(u(&dec, 8, 4) as usize))
    };
    for key in keys {
        if dec_head(&key) {
            let dec: Vec<u8> = md
                .iter()
                .zip(key.iter().cycle())
                .map(|(&b, &k)| b ^ k)
                .collect();
            return Some((key, dec));
        }
    }
    None
}

fn xor_whole_file(md: &[u8], len: u8) -> Option<(Vec<u8>, Vec<u8>)> {
    if len == 1 {
        for k in 1..=255u8 {
            let head: Vec<u8> = md[..md.len().min(32)].iter().map(|&b| b ^ k).collect();
            if u(&head, 0, 4) == 0xFAB1_1BAF
                && matches!(u(&head, 4, 4), 24..=130)
                && (64..4096).contains(&(u(&head, 8, 4) as usize))
            {
                return Some((vec![k], md.iter().map(|&b| b ^ k).collect()));
            }
        }
        return None;
    }
    xor_head(md, len)
}

/// Shannon entropy of the byte distribution, in bits per byte. A plain metadata header
/// is mostly zeros and small numbers (well under 4); strong encryption shows 7+.
pub(crate) fn entropy(d: &[u8]) -> f64 {
    if d.is_empty() {
        return 0.0;
    }
    let mut counts = [0usize; 256];
    for &b in d {
        counts[b as usize] += 1;
    }
    let n = d.len() as f64;
    -counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            p * p.log2()
        })
        .sum::<f64>()
}

/// Share of printable ASCII in a byte slice: tells a readable string table from an obfuscated one.
pub(crate) fn printable(d: &[u8]) -> f64 {
    if d.is_empty() {
        return 0.0;
    }
    d.iter().filter(|&&b| (0x20..0x7f).contains(&b)).count() as f64 / d.len() as f64
}

/// Letters, digits and spaces: a single-byte XOR key that lands every byte in the ASCII
/// range often exists (case flips); weighting spaces separates the real key from those.
fn textish(d: &[u8]) -> f64 {
    if d.is_empty() {
        return 0.0;
    }
    let (mut alnum, mut spaces) = (0usize, 0usize);
    for &b in d {
        if b.is_ascii_alphanumeric() {
            alnum += 1;
        } else if b == b' ' {
            spaces += 1;
        }
    }
    alnum as f64 / d.len() as f64 + 2.0 * spaces as f64 / d.len() as f64
}

/// Try every single-byte key on `d`'s head; return the best (key, score) above `min`,
/// scored on text-like bytes (letters, digits, spaces weighted).
pub(crate) fn xor_best(d: &[u8], min: f64) -> Option<(u8, f64)> {
    let head = &d[..d.len().min(4096)];
    let mut best = (0u8, min);
    for k in 1..=255u8 {
        let xored: Vec<u8> = head.iter().map(|&b| b ^ k).collect();
        let score = textish(&xored);
        if score > best.1 {
            best = (k, score);
        }
    }
    (best.0 != 0).then_some(best)
}
