//! The libil2cpp.so side: ELF section parsing, segmented memory dumps, and
//! rebuilding a loadable .so from them.

use super::*;
use std::io::{Read, Seek};

/// Read dump fragments for a `--so` input: a directory of `START-LENGTH.bin` files (hex,
/// optional 0x — the format the bundled Frida capture script writes), a `.json` manifest
/// (`[{"base": "0x..", "file": "..", "size": n}, ...]`) or a plain file (one segment at 0).
pub fn load_segments(path: &str) -> Result<(u64, Vec<Segment>), String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("{path}: {e}"))?;
    if meta.is_file() && !path.ends_with(".json") {
        let data = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        return Ok((0, vec![Segment { base: 0, data }]));
    }
    let mut segs: Vec<Segment> = Vec::new();
    let read_json = |p: &str| -> Result<Vec<Segment>, String> {
        let text = std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"))?;
        // {"base": "0x1000", "size": 4096, "file": "x.bin"} — objects in an array or one
        let parsed =
            serde_json::from_str::<serde_json::Value>(&text).map_err(|e| format!("{p}: {e}"))?;
        let entries: Vec<serde_json::Value> =
            parsed.as_array().cloned().unwrap_or_else(|| vec![parsed]);
        let mut out = Vec::new();
        for e in entries {
            let base = e
                .get("base")
                .and_then(|v| {
                    v.as_str()
                        .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                        .or_else(|| v.as_u64())
                })
                .ok_or_else(|| format!("{p}: an entry has no base"))?;
            let file = e
                .get("file")
                .and_then(|v| v.as_str())
                .ok_or_else(|| format!("{p}: an entry has no file"))?;
            let dir = std::path::Path::new(p)
                .parent()
                .map_or_else(|| std::path::PathBuf::from("."), ToOwned::to_owned);
            let fp = dir.join(file);
            let data = std::fs::read(&fp).map_err(|e| format!("{}: {e}", fp.display()))?;
            let size = e
                .get("size")
                .and_then(|v| v.as_u64())
                .unwrap_or(data.len() as u64);
            out.push(Segment {
                base,
                data: data[..(size as usize).min(data.len())].to_vec(),
            });
        }
        if out.is_empty() {
            return Err(format!("{p}: no segments listed"));
        }
        Ok(out)
    };
    if meta.is_file() {
        segs = read_json(path)?;
    } else {
        let dir = std::fs::read_dir(path).map_err(|e| format!("{path}: {e}"))?;
        let mut entries: Vec<std::path::PathBuf> = dir
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_file())
            .collect();
        entries.sort();
        for p in entries {
            let name = p
                .file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned());
            if name.ends_with(".json") {
                continue; // the manifest: covered by --so pointing at it directly
            }
            let stem = name.trim_end_matches(".bin").trim_end_matches(".raw");
            // START-LENGTH (hex, optional 0x); a bare hex name is a base with file length
            let parse_hex = |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok();
            let (base, len) = match stem.split_once(['-', '_']) {
                Some((a, b)) => match (parse_hex(a), parse_hex(b)) {
                    (Some(base), Some(len)) => (base, Some(len)),
                    _ => {
                        return Err(format!(
                            "{name}: fragment names are START-LENGTH hex (e.g. 7a1b2c3d000-7a1b2c5f000.bin)"
                        ));
                    }
                },
                None => match parse_hex(stem) {
                    Some(base) => (base, None),
                    None => {
                        return Err(format!(
                            "{name}: fragment names are START-LENGTH hex (e.g. 7a1b2c3d000-7a1b2c5f000.bin)"
                        ));
                    }
                },
            };
            let data = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            let len = len.unwrap_or(data.len() as u64);
            segs.push(Segment {
                base,
                data: data[..(len as usize).min(data.len())].to_vec(),
            });
        }
        if segs.is_empty() {
            return Err(format!(
                "{path}: no fragment files (START-LENGTH.bin) found"
            ));
        }
    }
    segs.sort_by_key(|s| s.base);
    let base_low = segs[0].base;
    Ok((base_low, segs))
}

/// Lay the fragments into one image: addresses become offsets from the lowest base,
/// gaps (memory the capture missed) fill with zeros. Returns the merged image.
pub fn merge_segments(base_low: u64, segs: &[Segment]) -> Result<Vec<u8>, String> {
    let end = segs
        .last()
        .map(|s| s.base + s.data.len() as u64)
        .ok_or("no segments")?;
    let span = end - base_low;
    if span > 2 << 30 {
        return Err(format!(
            "the fragments span {span:#x} bytes: the capture left huge gaps — dump the \
             module's contiguous ranges instead"
        ));
    }
    let mut img = vec![0u8; span as usize];
    for s in segs {
        let at = (s.base - base_low) as usize;
        img[at..at + s.data.len()].copy_from_slice(&s.data);
    }
    Ok(img)
}

/// Write the (merged or single) image as a loadable ELF — one PT_LOAD per fragment at its
/// original address (relative to the lowest base), plus matching section headers, so
/// IDA/Ghidra and apkscope itself load it with the same addresses the flat dump used.
pub fn rebuild_elf(arch: Arch, base_low: u64, segs: &[Segment], out: &str) -> Result<(), String> {
    let e_machine = match arch {
        Arch::Arm64 => 183u16,
        Arch::Arm32 => 40,
    };
    let is64 = arch == Arch::Arm64;
    // headers, then the fragment data (aligned), then shstrtab + section headers
    let mut names = String::from("\0");
    let mut name_at = Vec::new();
    for i in 0..segs.len() {
        name_at.push(names.len());
        names.push_str(&format!(".seg{i}\0"));
    }
    let strtab_at = names.len();
    names.push_str(".shstrtab\0");
    let ehsize = if is64 { 64 } else { 52 };
    let phentsize = if is64 { 56 } else { 32 };
    let shentsize = if is64 { 64 } else { 40 };
    let mut off = ehsize + segs.len() * phentsize;
    let mut data_at = Vec::new();
    for s in segs {
        off = (off + 0xf) & !0xf;
        data_at.push(off);
        off += s.data.len();
    }
    off = (off + 0xf) & !0xf;
    let shstr_at = off;
    off += names.len();
    off = (off + 0xf) & !0xf;
    let shoff = off;
    let shnum = segs.len() + 2; // null + segments + shstrtab

    let mut w = Vec::with_capacity(off + shnum * shentsize);
    let u16w = |w: &mut Vec<u8>, v: u16| w.extend_from_slice(&v.to_le_bytes());
    let u32w = |w: &mut Vec<u8>, v: u32| w.extend_from_slice(&v.to_le_bytes());
    let u64w = |w: &mut Vec<u8>, v: u64| w.extend_from_slice(&v.to_le_bytes());
    let wptr = |w: &mut Vec<u8>, v: u64| {
        if is64 {
            u64w(w, v);
        } else {
            u32w(w, v as u32);
        }
    };
    // ELF header
    w.extend_from_slice(&[
        0x7f,
        b'E',
        b'L',
        b'F',
        if is64 { 2 } else { 1 },
        1,
        1,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ]);
    u16w(&mut w, 3); // ET_DYN
    u16w(&mut w, e_machine);
    u32w(&mut w, 1); // version
    wptr(&mut w, 0); // entry
    wptr(&mut w, ehsize as u64); // phoff
    wptr(&mut w, shoff as u64); // shoff
    u32w(&mut w, 0x5000000); // flags (EABI v5, arm)
    u16w(&mut w, ehsize as u16);
    u16w(&mut w, phentsize as u16);
    u16w(&mut w, segs.len() as u16);
    u16w(&mut w, shentsize as u16);
    u16w(&mut w, shnum as u16);
    u16w(&mut w, shnum as u16 - 1); // shstrndx
    // program headers: one PT_LOAD (RWX) per fragment, at its original address
    for (i, s) in segs.iter().enumerate() {
        u32w(&mut w, 1); // PT_LOAD
        if is64 {
            u32w(&mut w, 7); // RWX
            u64w(&mut w, data_at[i] as u64);
            u64w(&mut w, s.base - base_low);
            u64w(&mut w, s.base - base_low);
            u64w(&mut w, s.data.len() as u64);
            u64w(&mut w, s.data.len() as u64);
            u64w(&mut w, 0x1000);
        } else {
            u32w(&mut w, data_at[i] as u32);
            u32w(&mut w, (s.base - base_low) as u32);
            u32w(&mut w, (s.base - base_low) as u32);
            u32w(&mut w, s.data.len() as u32);
            u32w(&mut w, s.data.len() as u32);
            u32w(&mut w, 7); // RWX
            u32w(&mut w, 0x1000);
        }
    }
    // fragment data
    for (i, s) in segs.iter().enumerate() {
        while w.len() < data_at[i] {
            w.push(0);
        }
        w.extend_from_slice(&s.data);
    }
    while w.len() < shstr_at {
        w.push(0);
    }
    w.extend_from_slice(names.as_bytes());
    while w.len() < shoff {
        w.push(0);
    }
    // section headers: null, one PROGBITS per fragment, shstrtab
    let shdr = |w: &mut Vec<u8>, name: u32, ty: u32, flags: u64, addr: u64, at: u64, size: u64| {
        u32w(w, name);
        u32w(w, ty);
        if is64 {
            u64w(w, flags);
            u64w(w, addr);
            u64w(w, at);
            u64w(w, size);
            u32w(w, 0); // link
            u32w(w, 0); // info
            u64w(w, 0x10); // addralign
            u64w(w, 0); // entsize
        } else {
            u32w(w, flags as u32);
            u32w(w, addr as u32);
            u32w(w, at as u32);
            u32w(w, size as u32);
            u32w(w, 0);
            u32w(w, 0);
            u32w(w, 0x10);
            u32w(w, 0);
        }
    };
    shdr(&mut w, 0, 0, 0, 0, 0, 0); // null
    for (i, s) in segs.iter().enumerate() {
        shdr(
            &mut w,
            name_at[i] as u32,
            1,   // PROGBITS
            0x7, // WAX
            s.base - base_low,
            data_at[i] as u64,
            s.data.len() as u64,
        );
    }
    shdr(
        &mut w,
        strtab_at as u32,
        3,
        0,
        0,
        shstr_at as u64,
        names.len() as u64,
    );
    std::fs::write(out, w).map_err(|e| format!("{out}: {e}"))
}

/// Of the libs found in a bundle, the one to read: the requested ABI, else arm64,
/// else armv7, else the first (reported and rejected later if it is not ARM).
pub(crate) fn pick_lib(
    libs: &[(String, Vec<u8>)],
    want: Option<&str>,
) -> Option<(String, Vec<u8>)> {
    let rank = |a: &str| match () {
        _ if Some(a) == want => 0,
        _ if a == "arm64-v8a" => 1,
        _ if a == "armeabi-v7a" || a == "armeabi" => 2,
        _ => 3,
    };
    libs.iter()
        .enumerate()
        .min_by_key(|(i, (a, _))| (rank(a), *i))
        .map(|(_, (a, b))| (a.clone(), b.clone()))
}

pub(crate) fn find<R: Read + Seek>(
    r: R,
    meta: &mut Option<Vec<u8>>,
    libs: &mut Vec<(String, Vec<u8>)>,
    depth: usize,
) -> Result<(), String> {
    let mut z = zip::ZipArchive::new(r).map_err(|e| e.to_string())?;
    for i in 0..z.len() {
        let mut f = z.by_index(i).map_err(|e| e.to_string())?;
        let n = f.name().map_err(|e| e.to_string())?.into_owned();
        // any ABI's libil2cpp.so; the best one is picked once everything is read
        let abi = || n.rsplit('/').nth(1).map(str::to_string).unwrap_or_default();
        // nested bundles recurse: .apk splits inside .xapk/.apks bundles, asset packs,
        // .obb expansions — the metadata can sit in the base while the matching ABI's
        // lib lives in a config split or an install-time asset pack
        let bundle = || {
            depth > 0
                && [
                    ".apk",
                    ".apks",
                    ".xapk",
                    ".apkm",
                    ".zip",
                    ".obb",
                    ".assetpack",
                ]
                .iter()
                .any(|e| n.to_lowercase().ends_with(e))
        };
        let kind = if meta.is_none() && n.ends_with("Metadata/global-metadata.dat") {
            1
        } else if n.ends_with("/libil2cpp.so") && !libs.iter().any(|(a, _)| *a == abi()) {
            2
        } else if bundle() {
            3
        } else {
            continue;
        };
        let mut buf = Vec::with_capacity(f.size() as usize);
        f.read_to_end(&mut buf).map_err(|e| format!("{n}: {e}"))?;
        match kind {
            1 => *meta = Some(buf),
            2 => libs.push((abi(), buf)),
            _ => find(std::io::Cursor::new(buf), meta, libs, depth - 1)
                .map_err(|e| format!("{n}: {e}"))?,
        }
    }
    Ok(())
}

// metadata header sections (v24-v31: offset+size pairs; v38+: offset+size+count triples).
// Pairs 0-19 (literals through typedefs) are identical for every version; the image and
// assembly pairs move when the header carries rgctx entries (v24.0/v24.1 only).

/// ELF sections of the lib: arm64 or armv7 (ELF32). Anything without the ELF magic is a
/// flat memory dump: one section at base 0, so addresses are file offsets, and the
/// arch is tried both ways by the caller.
pub(crate) fn sections(d: &[u8]) -> Result<(Vec<Sec>, Option<Arch>, bool), String> {
    if d.get(..4) != Some(b"\x7fELF") {
        return Ok((
            vec![Sec {
                ty: 1,
                flags: 6,
                addr: 0,
                off: 0,
                size: d.len() as u64,
            }],
            None,
            true,
        ));
    }
    let (arch, shoff, ent, n) = match (d[4], u(d, 18, 2)) {
        (2, 0xb7) => (
            Arch::Arm64,
            u(d, 0x28, 8) as usize,
            u(d, 0x3a, 2) as usize,
            u(d, 0x3c, 2) as usize,
        ),
        (1, 0x28) => (
            Arch::Arm32,
            u(d, 0x20, 4) as usize,
            u(d, 0x2e, 2) as usize,
            u(d, 0x30, 2) as usize,
        ),
        (2, m) => {
            return Err(format!(
                "libil2cpp.so is 64-bit but not arm64 (machine {m:#x})"
            ));
        }
        (1, m) => {
            return Err(format!(
                "libil2cpp.so is 32-bit but not arm (machine {m:#x})"
            ));
        }
        (c, _) => return Err(format!("libil2cpp.so has an unknown ELF class ({c})")),
    };
    let secs = (0..n)
        .map(|i| {
            let o = shoff + i * ent;
            if arch == Arch::Arm64 {
                Sec {
                    ty: u(d, o + 4, 4) as u32,
                    flags: u(d, o + 8, 8),
                    addr: u(d, o + 0x10, 8),
                    off: u(d, o + 0x18, 8),
                    size: u(d, o + 0x20, 8),
                }
            } else {
                Sec {
                    ty: u(d, o + 4, 4) as u32,
                    flags: u(d, o + 8, 4),
                    addr: u(d, o + 0xc, 4),
                    off: u(d, o + 0x10, 4),
                    size: u(d, o + 0x14, 4),
                }
            }
        })
        .collect();
    Ok((secs, Some(arch), false))
}
