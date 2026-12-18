//! global-metadata.dat: the header pairs, the per-version record layouts,
//! and the tables every dump reads (typedefs, methods, fields, images, usages).

use super::*;
use std::collections::{HashMap, HashSet};

pub(crate) const LITERALS: usize = 0;
pub(crate) const LITERAL_DATA: usize = 1;
pub(crate) const STRINGS: usize = 2;
pub(crate) const METHODS: usize = 5;
pub(crate) const FIELDS: usize = 11;
pub(crate) const GENERIC_PARAMS: usize = 12;
pub(crate) const TYPEDEFS: usize = 19;
// fixed index of the images pair for every version that has no rgctx pair before it
pub(crate) const IMAGES: usize = 20;
pub(crate) const ASSEMBLIES: usize = 21;
// v24.0/v24.1: rgctx(20) images(21) usage-lists(23) usage-pairs(24)
// v24.2-v24.5:                 images(20) assemblies(21) usage-lists(22) usage-pairs(23)
pub(crate) const RGCTX_IMAGES: usize = 21;
pub(crate) const RGCTX_USAGE_LISTS: usize = 23;
pub(crate) const RGCTX_USAGE_PAIRS: usize = 24;
pub(crate) const USAGE_LISTS: usize = 22;
pub(crate) const USAGE_PAIRS: usize = 23;

impl Layout {
    /// The Unity 6 (v38+) sizes as the shipped code derived them: field = 8+T,
    /// typedef = 68+3T+G, method = 24+TD+T+G, all indices 1, 2 or 4 bytes wide.
    fn v38(sec: &[(usize, usize, usize)], ver: u32) -> Result<Layout, String> {
        let rec = |i: usize| sec[i].1 / sec[i].2.max(1);
        let bad = || format!("metadata v{ver}: unexpected record sizes");
        let t = rec(FIELDS).checked_sub(8).ok_or_else(bad)?;
        let g = rec(TYPEDEFS).checked_sub(68 + 3 * t).ok_or_else(bad)?;
        let td = rec(METHODS).checked_sub(24 + t + g).ok_or_else(bad)?;
        if ![t, g, td].iter().all(|w| [1, 2, 4].contains(w)) {
            return Err(bad());
        }
        let base = 8 + 3 * t + g;
        Ok(Layout {
            typedef_rec: 68 + 3 * t + g,
            method_rec: 24 + td + t + g,
            field_rec: 8 + t,
            image_rec: rec(IMAGES),
            td_parent: 8 + 2 * t,
            td_element: None, // removed in v35, before v38
            td_byval: 8 + t,
            td_field_start: base + 4,
            td_method_start: base + 8,
            td_method_count: base + 36,
            td_field_count: base + 40,
            td_bitfield: base + 52,
            td_token: base + 56,
            m_name: 0,
            m_token: 12 + td + t + g,
            m_method_index: None,
            f_name: 0,
            f_type: 4,
            f_token: 4 + t,
            type_w: t,
            i_first: 8,
            i_count: 8 + td,
            counts_from_header: true,
            i_first_w: td,
            i_count_w: td,
            images: IMAGES,
            usage_lists: None,
            usage_pairs: None,
        })
    }

    /// v31 (Unity 2022.3.34+/6000.0.10+): every index is int32; typedefs still have
    /// ElementTypeIndex (an enum's underlying type), the method record adds
    /// returnParameterToken. v27.0-v29.1 share the typedef and field records but carry
    /// the shorter method record — see [`Layout::v27`].
    fn v31() -> Layout {
        Layout {
            typedef_rec: 88,
            method_rec: 36,
            field_rec: 12,
            image_rec: 40,
            td_parent: 16,
            td_element: Some(20),
            td_byval: 8,
            td_field_start: 32,
            td_method_start: 36,
            td_method_count: 64,
            td_field_count: 68,
            td_bitfield: 80,
            td_token: 84,
            m_name: 0,
            m_token: 24,
            m_method_index: None,
            f_name: 0,
            f_type: 4,
            f_token: 8,
            type_w: 4,
            i_first: 8,
            i_count: 12,
            counts_from_header: false,
            i_first_w: 4,
            i_count_w: 4,
            images: IMAGES,
            usage_lists: None,
            usage_pairs: None,
        }
    }

    /// v27.0-v29.1 (Unity 2020.2-2023.x): the typedef loses byrefTypeIndex (88 bytes, same
    /// shape as v31), the method record has no returnParameterToken (32 bytes).
    fn v27() -> Layout {
        let mut l = Layout::v31();
        l.method_rec = 32;
        l.m_token = 20;
        l
    }

    /// The v24 family. `sub`: 0 = v24.0 (Unity 2017.1-2018.2, customAttributeIndex in every
    /// record, rgctx in typedef/method, 32-byte image records), 1 = v24.1 (2018.3-2019.1,
    /// rgctx and methodIndex kept, customAttributeIndex gone), 2 = v24.2-24.3 (2019.1-2019.4,
    /// rgctx gone, header's first section at 264), 4 = v24.4-24.5 (2019.4-2020.1; only the
    /// assembly records differ from v24.2, which this code never reads).
    /// Field/typedef offsets come from MetadataClass.cs: name(0) namespaceIndex(4), then
    /// per-version fields, then flags/fieldStart/methodStart... then 8 ushorts, bitfield, token.
    fn v24(sub: u8) -> Layout {
        // byte offset of each field in the typedef record, given which fields are present
        let (has_custom, has_rgctx) = (sub == 0, sub <= 1);
        let mut l = Layout::v27();
        l.method_rec = if sub == 0 {
            56
        } else if sub == 1 {
            52
        } else {
            32
        };
        l.m_method_index = (sub <= 1).then_some(if sub == 0 { 24 } else { 20 });
        l.m_token = if sub == 0 {
            44
        } else if sub == 1 {
            40
        } else {
            20
        };
        l.f_token = if sub == 0 { 12 } else { 8 };
        l.field_rec = if sub == 0 { 16 } else { 12 };
        l.image_rec = if sub == 0 { 32 } else { 40 };
        l.images = if sub <= 1 { RGCTX_IMAGES } else { IMAGES };
        let usage = if sub <= 1 {
            (Some(RGCTX_USAGE_LISTS), Some(RGCTX_USAGE_PAIRS))
        } else {
            (Some(USAGE_LISTS), Some(USAGE_PAIRS))
        };
        l.usage_lists = usage.0;
        l.usage_pairs = usage.1;
        // typedef: name(0) ns(4) [customAttributeIndex] byval byref declaring parent element
        // [rgctxStart rgctxCount] genericContainer flags fieldStart methodStart ...
        // (byrefTypeIndex is present in every v24, gone at v27)
        let mut o = 8; // past name + namespaceIndex
        if has_custom {
            o += 4; // customAttributeIndex
        }
        l.td_byval = o;
        o += 4;
        o += 4; // byrefTypeIndex
        o += 4; // declaringTypeIndex
        l.td_parent = o;
        o += 4;
        l.td_element = Some(o);
        o += 4;
        if has_rgctx {
            o += 8; // rgctxStartIndex + rgctxCount
        }
        o += 4; // genericContainerIndex
        o += 4; // flags
        l.td_field_start = o;
        o += 4;
        l.td_method_start = o;
        // methodStart + eventStart propertyStart nestedTypesStart interfacesStart
        // vtableStart interfaceOffsetsStart (7 x 4) then 8 ushorts (16), bitfield (4), token (4)
        o += 7 * 4 + 16 + 4 + 4;
        l.td_token = o - 4;
        l.td_bitfield = o - 8;
        // the 8 ushorts sit right before the bitfield: method_count, property_count,
        // field_count, event_count, nested_count, vtable_count, interfaces_count, ...
        l.td_method_count = o - 24;
        l.td_field_count = o - 20;
        l.typedef_rec = o;
        l
    }
}

impl Meta {
    pub(crate) fn parse(md: &[u8]) -> Result<Meta, String> {
        let (md, mut protected) = unprotect(md);
        if u(&md, 0, 4) != 0xFAB1_1BAF {
            // report why, instead of a bare "encrypted?": the plain header is mostly zeros,
            // so high entropy means a real cipher this code cannot undo
            let head = &md[..md.len().min(512)];
            let e = entropy(head);
            return Err(format!(
                "global-metadata.dat is not plain IL2CPP metadata: no XOR key decodes it \
                 (header entropy {e:.2} bits/byte{})",
                if e > 6.0 {
                    ", an encrypted or packed file — dump it from memory after the game decrypts it"
                } else {
                    ", a damaged or truncated file"
                }
            ));
        }
        let ver = u(&md, 4, 4) as u32;
        if !(24..=31).contains(&ver) && ver < 38 {
            return Err(format!(
                "metadata v{ver}: only v24-v31 (Unity 2017.1-2023.x) and v38+ (Unity 6) are supported so far"
            ));
        }
        let (stride, triple) = if ver >= 38 {
            (12usize, true)
        } else {
            (8, false)
        };
        let mut sec: Vec<(usize, usize, usize)> = (0..31)
            .map(|i| {
                let o = 8 + i * stride;
                (u(&md, o, 4) as usize, u(&md, o + 4, 4) as usize, {
                    if triple { u(&md, o + 8, 4) as usize } else { 0 }
                })
            })
            .collect();
        // v24 subversion, exactly how Il2CppDumper tells the families apart: the header
        // shape (the first section sits at 264 bytes for v24.2+, not with rgctx at 20)
        // and, for v24.0/v24.1, image records read with the v24.0 stride have wrong tokens.
        // v24.3/v24.5 differ from 24.2/24.4 only in assembly records this code never reads.
        let (lay, sub) = if ver >= 38 {
            (Layout::v38(&sec, ver)?, 0)
        } else if ver == 24 {
            if sec[LITERALS].0 == 264 {
                let imgs = sec[IMAGES].1 / 40;
                let asm = sec[ASSEMBLIES].1;
                let sub = if asm / 68 < imgs { 4 } else { 2 };
                (Layout::v24(sub as u8), sub)
            } else {
                let (imgs, at) = (sec[RGCTX_IMAGES].1 / 32, sec[RGCTX_IMAGES].0);
                let v241 = (0..imgs).any(|k| u(&md, at + k * 32 + 28, 4) != 1);
                let sub = if v241 { 1 } else { 0 };
                (Layout::v24(sub as u8), sub)
            }
        } else if ver <= 29 {
            (Layout::v27(), 0)
        } else {
            (Layout::v31(), 0)
        };
        let detail = if ver == 24 {
            match sub {
                0 => "24.0".into(),
                1 => "24.1".into(),
                2 => "24.2".into(),
                _ => "24.4".into(),
            }
        } else {
            ver.to_string()
        };
        let images = lay.images;
        // a runtime patch or corruption can leave sections pointing outside the file:
        // clamp what hangs over the edge and remember the repair (per-section confidence)
        let mut salvage: Vec<String> = Vec::new();
        let mut clamped: HashSet<usize> = HashSet::new();
        let file_len = md.len();
        let names = |i: usize| {
            [
                (LITERALS, "string literals"),
                (LITERAL_DATA, "string literal data"),
                (STRINGS, "strings"),
                (METHODS, "methods"),
                (FIELDS, "fields"),
                (GENERIC_PARAMS, "generic parameters"),
                (TYPEDEFS, "typedefs"),
                (IMAGES, "images"),
                (RGCTX_IMAGES, "images"),
                (ASSEMBLIES, "assemblies"),
            ]
            .iter()
            .find(|(k, _)| *k == i)
            .map(|(_, n)| *n)
            .unwrap_or("section")
        };
        for (i, entry) in sec.iter_mut().enumerate().take(31) {
            if (i <= TYPEDEFS || i == images || i == images + 1) && entry.1 > 0 {
                let (off, size) = (entry.0, entry.1);
                if off >= file_len {
                    salvage.push(format!(
                        "{} section offset {off:#x} is past the file end ({file_len}): dropped",
                        names(i)
                    ));
                    *entry = (0, 0, 0);
                    clamped.insert(i);
                } else if off + size > file_len {
                    salvage.push(format!(
                        "{} section runs past the file end: size clamped {size:#x} -> {:#x}",
                        names(i),
                        file_len - off
                    ));
                    entry.1 = file_len - off;
                    clamped.insert(i);
                }
            }
        }
        // pair headers carry no counts: table sizes divide by the record sizes
        if !lay.counts_from_header {
            for i in [LITERALS, TYPEDEFS, METHODS, FIELDS, images] {
                let rec = match i {
                    TYPEDEFS => lay.typedef_rec,
                    METHODS => lay.method_rec,
                    FIELDS => lay.field_rec,
                    LITERALS => 8,
                    _ => lay.image_rec,
                };
                sec[i].2 = sec[i].1 / rec.max(1);
            }
        }
        let td_count = sec[TYPEDEFS].2;
        let img_count = sec[images].2;
        // the literal data blob: kept apart so a detected XOR key can patch just it
        let (ld, lsize) = (sec[LITERAL_DATA].0, sec[LITERAL_DATA].1);
        let mut blob = md.get(ld..ld + lsize).unwrap_or_default().to_vec();
        let mut lit_table = literals(&blob, &md, &sec, &lay);
        // a literal blob that decodes to garbage: some protections single-byte-XOR just it.
        // Detected on the raw bytes: lossy UTF-8 decoding already destroys the pattern.
        if !lit_table.is_empty()
            && printable(&blob[..blob.len().min(4096)]) < 0.8
            && let Some((k, _)) = xor_best(&blob, 0.99)
        {
            note(
                &mut protected,
                format!("string-literal data single-byte XOR key {k:#04x}"),
            );
            for c in blob.iter_mut() {
                *c ^= k;
            }
            lit_table = literals(&blob, &md, &sec, &lay);
        }
        // obfuscated string table: the metadata still parses, but names read as garbage
        let strings = md.get(sec[STRINGS].0..(sec[STRINGS].0 + sec[STRINGS].1).min(md.len()));
        if printable(strings.unwrap_or_default()) < 0.8 {
            note(
                &mut protected,
                "string table looks encrypted/obfuscated (unknown cipher): names may read as garbage"
                    .into(),
            );
        }
        Ok(Meta {
            md,
            ver,
            sub,
            detail,
            sec,
            lay,
            td_count,
            img_count,
            literals: lit_table,
            protected,
            salvage,
            clamped,
        })
    }

    pub(crate) fn s(&self, i: u64) -> String {
        cstr(&self.md, self.sec[STRINGS].0 + i as usize).to_string()
    }
}

/// The string-literal table: v31 stores {length, dataIndex} records; v38+ a plain offset
/// array, the last string running to the end of the data blob.
pub(crate) fn literals(
    blob: &[u8],
    md: &[u8],
    sec: &[(usize, usize, usize)],
    lay: &Layout,
) -> Vec<String> {
    let lo = sec[LITERALS].0;
    let lsize = sec[LITERAL_DATA].1;
    if lay.counts_from_header {
        let n = sec[LITERALS].2;
        let offs: Vec<usize> = (0..n).map(|i| u(md, lo + i * 4, 4) as usize).collect();
        offs.iter()
            .zip(offs.iter().skip(1).chain([&lsize]))
            .map(|(&a, &b)| {
                String::from_utf8_lossy(blob.get(a..b).unwrap_or_default()).into_owned()
            })
            .collect()
    } else {
        (0..sec[LITERALS].2)
            .map(|i| {
                let r = lo + i * 8;
                let (len, at) = (u(md, r, 4) as usize, u(md, r + 4, 4) as usize);
                String::from_utf8_lossy(blob.get(at..at + len).unwrap_or_default()).into_owned()
            })
            .collect()
    }
}

/// Pre-v27 literal-use mapping: the metadata's usage pairs say which metadataUsages slot
/// (by destination index) holds which string literal (encoded source kind 5); the
/// registration gives the slot array's address. Slot address -> literal index.
pub(crate) fn usage_map(g: &Game, meta: &Meta) -> HashMap<u64, usize> {
    let mut out = HashMap::new();
    let Some(r) = g.regs.as_ref() else {
        return out;
    };
    if r.metadata_usages == 0 {
        return out;
    }
    let (Some(pl), Some(pp)) = (meta.lay.usage_lists, meta.lay.usage_pairs) else {
        return out;
    };
    let (lists, pairs) = (&meta.sec[pl], &meta.sec[pp]);
    let p = g.arch.ptr();
    for l in 0..lists.1 / 8 {
        let lo = lists.0 + l * 8;
        let (start, count) = (u(&meta.md, lo, 4) as usize, u(&meta.md, lo + 4, 4) as usize);
        for i in 0..count {
            let k = start + i;
            let po = pairs.0 + k * 8;
            if po + 8 > pairs.0 + pairs.1 {
                continue;
            }
            let (dest, enc) = (u(&meta.md, po, 4), u(&meta.md, po + 4, 4) as u32);
            // pre-27 encoding: kind in bits 31..29, the index in the low 29 bits
            if enc >> 29 == 5 {
                out.insert(r.metadata_usages + dest * p, (enc & 0x1fff_ffff) as usize);
            }
        }
    }
    out
}

/// metadata version (+ v24 sub-family) -> engine version range, for games whose .so has
/// no version string. One metadata version spans several Unity releases; the mapping is
/// verified against Il2CppInspector's table, Il2CppDumper's support commits and the
/// METADATA_VERSION constants of Unity's own runtime headers (2022.3.34 and 6000.0.10
/// bumped v29 to v31; v38+ is Unity 6 / 6000.3+).
pub(crate) fn unity_from_meta(ver: u32, sub: u32) -> Option<&'static str> {
    Some(match (ver, sub) {
        (24, 0) => "2017.1-2018.2",
        (24, 1) => "2018.3-2019.1",
        (24, 2) => "2019.1-2019.3",
        (24, 4) => "2019.4-2020.1",
        (27, _) => "2020.2-2021.1",
        (29, _) => "2021.2-2023.x",
        (31, _) => "2022.3.34+ / 2023.x / 6000.0",
        (33, _) | (35, _) => "6000.1+",
        (38, _) | (39, _) => "6000.3+ / Unity 6",
        _ => return None,
    })
}

/// A Unity version string as it appears in libil2cpp.so ("2022.3.16f1", "6000.0.0b1", "5.6.1p1").
pub(crate) fn parse_unity_version(s: &str) -> Option<&str> {
    let b = s.as_bytes();
    let digits = |i: usize, j: usize| b[i..j].iter().all(|c| c.is_ascii_digit());
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || b.get(i) != Some(&b'.') {
        return None;
    }
    let major = s[..i].parse::<u32>().ok()?;
    if !matches!(major, 5 | 6 | 2017..=2026 | 6000) {
        return None;
    }
    let mut j = i + 1;
    while j < b.len() && b[j].is_ascii_digit() {
        j += 1;
    }
    if j == i + 1 || digits(i + 1, j).then_some(b.get(j)).flatten() != Some(&b'.') {
        return None;
    }
    let mut k = j + 1;
    while k < b.len() && b[k].is_ascii_digit() {
        k += 1;
    }
    if k == j + 1 {
        return None;
    }
    let tail = &s[k..];
    let tb = tail.as_bytes();
    let ok = tail.is_empty()
        || (tb.len() >= 2
            && matches!(tb[0], b'f' | b'p' | b'b')
            && tb[1..].iter().all(|c| c.is_ascii_digit()));
    ok.then_some(s)
}
