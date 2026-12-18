//! Unity IL2CPP games: C# method names and addresses, string constants, and which method uses
//! which string, read from `global-metadata.dat` + `libil2cpp.so` without decompiling everything.
//! Metadata v24.0 through v31 (Unity 2017.1-2023.x, layouts verified against Il2CppDumper and
//! Unity's own runtime headers) and v38+ (Unity 6); the binary side reads arm64-v8a and
//! armeabi-v7a (ELF32), stripped or not, plus flat memory dumps of either.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

fn u(d: &[u8], off: usize, n: usize) -> u64 {
    d.get(off..off + n)
        .map_or(0, |b| b.iter().rev().fold(0, |a, &x| (a << 8) | x as u64))
}

fn cstr(d: &[u8], off: usize) -> &str {
    let s = d.get(off..).unwrap_or_default();
    std::str::from_utf8(&s[..s.iter().position(|&b| b == 0).unwrap_or(s.len())]).unwrap_or("?")
}

/// The lib's instruction set; sets the pointer width used everywhere below.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arch {
    Arm64,
    Arm32,
}

impl Arch {
    fn ptr(self) -> u64 {
        match self {
            Arch::Arm64 => 8,
            Arch::Arm32 => 4,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Arch::Arm64 => "arm64-v8a",
            Arch::Arm32 => "armeabi-v7a",
        }
    }
}

pub struct Method {
    pub addr: u64,
    pub image: String,
    /// `Namespace.Class::Method`
    pub name: String,
    /// arm32: the method pointer had the Thumb bit set; `addr` has it cleared
    pub thumb: bool,
}

/// One class of the dump: name, fields with resolved types and offsets.
pub struct ClassDef {
    pub image: String,
    pub name: String,
    pub index: u32,
    pub token: u32,
    pub valuetype: bool,
    pub enum_type: Option<String>,
    pub parent: Option<String>,
    /// instance size: the binary's sizes table when found, else computed (see `size_computed`)
    pub size: Option<i64>,
    pub size_computed: bool,
    /// "binary" (the metadata registration's field-offset tables), "computed" (field
    /// order, type sizes, alignment, inheritance — an estimate, marked as such) or "" (none)
    pub offsets: &'static str,
    /// Some(reason) when the member names look machine-renamed (the rename obfuscators
    /// use): in a renamed game the flagged classes are the game's own logic — Unity and
    /// BCL classes keep their real names. A lead, not a verdict.
    pub obfuscated: Option<String>,
    pub fields: Vec<FieldDef>,
}

pub struct FieldDef {
    pub name: String,
    pub type_name: String,
    /// instance offset; negative = static (il2cpp marks statics this way); None = unknown
    pub offset: Option<i64>,
    pub token: u32,
    /// FIELD_ATTRIBUTE_STATIC (from the field's Il2CppType attrs, or a negative table offset)
    pub static_: bool,
    /// FIELD_ATTRIBUTE_LITERAL: a const, no storage
    pub const_: bool,
}

#[derive(Clone, Debug)]
struct Sec {
    addr: u64,
    off: u64,
    size: u64,
    ty: u32,
    flags: u64,
}

/// What the signature scan found in a stripped binary: the Il2CppMetadataRegistration
/// (types, field offsets, sizes) and the code-gen module array — the tail of
/// Il2CppCodeRegistration, which holds every per-assembly method pointer table.
pub struct Regs {
    pub addr: u64,
    pub code_gen_modules: u64,
    /// pre-v27: the metadataUsages slot array (0 when the version has none)
    pub metadata_usages: u64,
    types: u64,
    num_types: u64,
    field_offsets: u64,
    sizes: u64,
}

pub struct Game {
    so: Vec<u8>,
    secs: Vec<Sec>,
    pub arch: Arch,
    /// no ELF headers: `so` is a dumped image, addresses are file offsets
    pub flat: bool,
    /// ABI dir the lib was taken from (None for raw `--so` input)
    pub abi: Option<String>,
    /// R_*_RELATIVE: where -> value
    rel: HashMap<u64, u64>,
    /// sorted by address; methods that share one body (identical code folding) share an address
    pub methods: Vec<Method>,
    pub literals: Vec<String>,
    pub meta_ver: u32,
    /// version detail as a string: "31", "24.2", "29"... (metadata_version is the plain int)
    pub meta_detail: String,
    /// (version, estimated): from the .so's version string, or guessed from the metadata version
    pub unity: Option<(String, bool)>,
    /// set when a protection was detected (and handled, or reported as unreadable)
    pub protected: Option<String>,
    pub regs: Option<Regs>,
    /// filled when the caller asked for a dump
    pub classes: Vec<ClassDef>,
    /// pre-v27 binaries: metadataUsages[dest] slot address -> string-literal index (from
    /// the metadata usage pairs; those games reference literals through these slots)
    usages: HashMap<u64, usize>,
    /// the binary's Il2CppType table — the registration's when found, else located by its
    /// own scan (a run of pointers to {data, bits} structs validated by the typedefs'
    /// byval indices); field type names, attrs and computed offsets all come from it
    types: Option<Types>,
    /// what the metadata parse had to repair (runtime-patched or corrupt sections)
    pub salvage: Vec<String>,
    /// the tables the dump reads, with their per-section confidence
    pub sections: Vec<SectionInfo>,
    /// what a dump could not get (registration, types table, classes) — populated so
    /// --dump --json reports failures explicitly instead of reading as null-less
    pub failures: Vec<String>,
    /// served from the parsed-dump cache: no code bytes, scans and AOB need a full load
    pub cached: bool,
}

/// One metadata table the dump reads: offset, size, record count, and whether the parse
/// had to clamp it (a runtime patch or corruption).
#[derive(Clone)]
pub struct SectionInfo {
    pub name: String,
    pub offset: usize,
    pub size: usize,
    pub count: usize,
    pub clamped: bool,
}

/// The binary's Il2CppType table: an array of pointers to Il2CppType structs.
#[derive(Clone, Copy)]
struct Types {
    addr: u64,
    count: u64,
}

/// The ABI of the connected device (`ro.product.cpu.abi` via adb), if one is: used to
/// pick the split's lib without a manual `--abi`. None when adb is missing, no device is
/// attached or several are (then pass --device or --abi).
pub fn device_abi(device: Option<&str>) -> Option<String> {
    let out = crate::install::adb(device, &["shell", "getprop", "ro.product.cpu.abi"]).ok()?;
    let abi = out.trim();
    (abi == "arm64-v8a"
        || abi == "armeabi-v7a"
        || abi == "armeabi"
        || abi == "x86_64"
        || abi == "x86")
        .then(|| abi.to_string())
}

/// Pull `global-metadata.dat` and a `libil2cpp.so` of any ABI out of APKs, split APKs or
/// `.xapk`/`.apks` bundles. `abi` prefers that split's lib (default: the connected
/// device's ABI when one is, else arm64, else armv7, else the first one found).
pub fn load(paths: &[String], abi: Option<&str>, dump: bool) -> Result<Game, String> {
    let (mut meta, mut libs) = (None, Vec::new());
    for p in paths {
        let f = std::fs::File::open(p).map_err(|e| format!("{p}: {e}"))?;
        find(f, &mut meta, &mut libs, 3).map_err(|e| format!("{p}: {e}"))?;
    }
    let meta = meta.ok_or("no global-metadata.dat found (not a Unity IL2CPP game?)")?;
    // no --abi: a connected device's ABI picks the split (native-bridge emulators run
    // arm-on-x86, so the device list is the truth, not this machine's)
    let abi = match abi {
        Some(a) => Some(a.to_string()),
        None => device_abi(None).map(|a| {
            crate::note!("no --abi: using {a}, the connected device's ABI");
            a
        }),
    };
    let lib = pick_lib(&libs, abi.as_deref())
        .ok_or("no lib/<abi>/libil2cpp.so found; pass the ABI split APK too, the .xapk, or use --so/--metadata with raw files")?;
    let (a, buf) = lib;
    // the parsed-dump cache: same metadata + lib contents serve the dump without
    // re-parsing or re-scanning
    if dump && let Some(g) = cache_read(&meta, &buf, Some(&a)) {
        crate::note!("served from the parsed-dump cache (--no-cache re-parses)");
        return Ok(g);
    }
    let g = Game::new(&meta, buf, Some(a.clone()), dump)?;
    if dump && !g.cached {
        cache_write(&g, &meta, &g.so, Some(&a));
    }
    Ok(g)
}

/// Raw pair input: a `libil2cpp.so` (or a memory dump of one) plus a `global-metadata.dat`.
/// One memory-dump fragment: the address it was captured at and its bytes.
pub struct Segment {
    pub base: u64,
    pub data: Vec<u8>,
}

/// The parsed-dump cache path for one metadata+lib pair: keyed by the FNV-1a hash of
/// both files' contents, the ABI and the apkscope version. --dump results live here so
/// repeated --field / --method-listing / --literals queries skip the parse and the
/// signature scans.
pub fn dump_cache_path(meta: &[u8], so: &[u8], abi: Option<&str>) -> std::path::PathBuf {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for part in [
        meta,
        so,
        abi.unwrap_or("").as_bytes(),
        env!("CARGO_PKG_VERSION").as_bytes(),
    ] {
        for &b in part {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    }
    crate::cache::root()
        .join("il2cpp")
        .join(format!("{h:016x}.json"))
}

/// Serve a --dump from the cache when the pair was parsed before: same metadata + lib
/// contents (and ABI and apkscope version). `abi` is part of the key because a different
/// split's lib resolves different addresses.
pub fn cache_read(meta: &[u8], so: &[u8], abi: Option<&str>) -> Option<Game> {
    let path = dump_cache_path(meta, so, abi);
    let text = std::fs::read_to_string(path).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&text).ok()?;
    Game::from_cache(&doc).ok()
}

/// Write a --dump result to the cache (atomically: a temp file, then rename).
pub fn cache_write(g: &Game, meta: &[u8], so: &[u8], abi: Option<&str>) {
    let path = dump_cache_path(meta, so, abi);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    let doc = g.dump_doc();
    if std::fs::write(&tmp, format!("{doc}\n")).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
        crate::note!("cached the parsed dump for next time (--no-cache skips reading it)");
    }
}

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
fn pick_lib(libs: &[(String, Vec<u8>)], want: Option<&str>) -> Option<(String, Vec<u8>)> {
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

fn find<R: Read + Seek>(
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
const LITERALS: usize = 0;
const LITERAL_DATA: usize = 1;
const STRINGS: usize = 2;
const METHODS: usize = 5;
const FIELDS: usize = 11;
const GENERIC_PARAMS: usize = 12;
const TYPEDEFS: usize = 19;
// fixed index of the images pair for every version that has no rgctx pair before it
const IMAGES: usize = 20;
const ASSEMBLIES: usize = 21;
// v24.0/v24.1: rgctx(20) images(21) usage-lists(23) usage-pairs(24)
// v24.2-v24.5:                 images(20) assemblies(21) usage-lists(22) usage-pairs(23)
const RGCTX_IMAGES: usize = 21;
const RGCTX_USAGE_LISTS: usize = 23;
const RGCTX_USAGE_PAIRS: usize = 24;
const USAGE_LISTS: usize = 22;
const USAGE_PAIRS: usize = 23;

/// A string-literal hit: (address, its index in the string table).
pub type LitHit = (u64, usize);
/// A direct call: (address, target address).
pub type CallHit = (u64, u64);

/// Record layout of the metadata tables. v38+ compresses table indices to 1/2/4 bytes
/// (widths derived from the record sizes); v31 uses fixed 4-byte indices and its method
/// record carries a returnParameterToken; v24-v29 differ in the fields each record carries
/// (customAttributeIndex <= v24.0, rgctx/methodIndex <= v24.1, byrefTypeIndex <= v24.5,
/// returnParameterToken >= v31) — one constructor per family, all offsets verified against
/// Il2CppDumper's MetadataClass.cs [Version] attributes and Unity's own runtime headers.
struct Layout {
    typedef_rec: usize,
    method_rec: usize,
    field_rec: usize,
    image_rec: usize,
    td_parent: usize,
    td_element: Option<usize>,
    /// byvalTypeIndex: the binary type-table index of the type itself (v24.0: +12, else +8)
    td_byval: usize,
    td_field_start: usize,
    td_method_start: usize,
    td_method_count: usize,
    td_field_count: usize,
    td_bitfield: usize,
    td_token: usize,
    m_name: usize,
    m_token: usize,
    /// v24.0/v24.1: the method record's methodIndex, an index into the flat
    /// method-pointer array at the head of Il2CppCodeRegistration (gone in v24.2+)
    m_method_index: Option<usize>,
    f_name: usize,
    f_type: usize,
    f_token: usize,
    /// width of a field's type index
    type_w: usize,
    i_first: usize,
    i_count: usize,
    /// v38+: counts come from the header (12-byte stride); v31: section size / record size
    counts_from_header: bool,
    /// width of the image record's first-type-index / type-count fields
    i_first_w: usize,
    i_count_w: usize,
    /// index of the images pair in the header (v24.0/v24.1: 21 — rgctx sits at 20)
    images: usize,
    /// metadataUsageLists/Pairs pair indices, present only <= v24.5 (pre-27 binaries
    /// reference literals through the metadataUsages slots they describe)
    usage_lists: Option<usize>,
    usage_pairs: Option<usize>,
}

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

/// The parsed metadata: sections, layout, literals, and the string tables' state.
struct Meta {
    md: Cow<'static, [u8]>,
    ver: u32,
    /// v24 sub-family as the int part (0, 1, 2 for 24.2-24.3, 4 for 24.4-24.5); 0 otherwise
    sub: u32,
    /// "31", "24.2", "29"...: the version to show (metadata_version is the plain int)
    detail: String,
    sec: Vec<(usize, usize, usize)>,
    lay: Layout,
    td_count: usize,
    img_count: usize,
    literals: Vec<String>,
    protected: Option<String>,
    /// what a runtime patch or corruption forced the parser to repair, section by section
    salvage: Vec<String>,
    /// the section indices `salvage` talks about (the dump reports them as not `ok`)
    clamped: HashSet<usize>,
}

impl Meta {
    fn parse(md: &[u8]) -> Result<Meta, String> {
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

    fn s(&self, i: u64) -> String {
        cstr(&self.md, self.sec[STRINGS].0 + i as usize).to_string()
    }
}

fn note(p: &mut Option<String>, line: String) {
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
fn unprotect(md: &[u8]) -> (Cow<'static, [u8]>, Option<String>) {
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
fn entropy(d: &[u8]) -> f64 {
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

/// The string-literal table: v31 stores {length, dataIndex} records; v38+ a plain offset
/// array, the last string running to the end of the data blob.
fn literals(blob: &[u8], md: &[u8], sec: &[(usize, usize, usize)], lay: &Layout) -> Vec<String> {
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

/// Share of printable ASCII in a byte slice: tells a readable string table from an obfuscated one.
fn printable(d: &[u8]) -> f64 {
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
fn xor_best(d: &[u8], min: f64) -> Option<(u8, f64)> {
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

/// Pre-v27 literal-use mapping: the metadata's usage pairs say which metadataUsages slot
/// (by destination index) holds which string literal (encoded source kind 5); the
/// registration gives the slot array's address. Slot address -> literal index.
fn usage_map(g: &Game, meta: &Meta) -> HashMap<u64, usize> {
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
fn unity_from_meta(ver: u32, sub: u32) -> Option<&'static str> {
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
fn parse_unity_version(s: &str) -> Option<&str> {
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

impl Game {
    pub fn new(md: &[u8], so: Vec<u8>, abi: Option<String>, dump: bool) -> Result<Game, String> {
        let meta = Meta::parse(md)?;
        let (secs, elf_arch, flat) = sections(&so)?;
        match elf_arch {
            Some(a) => Game::build(&meta, so, secs, a, flat, abi, dump),
            // a flat dump says nothing about the pointer width: the arch that resolves
            // more method bodies wins (arm64 tried first: most dumps are arm64)
            None => {
                let g64 = Game::build(
                    &meta,
                    so.clone(),
                    secs.clone(),
                    Arch::Arm64,
                    true,
                    None,
                    dump,
                )?;
                if !g64.methods.is_empty() {
                    return Ok(g64);
                }
                Game::build(&meta, so, secs, Arch::Arm32, true, None, dump)
            }
        }
    }

    fn build(
        meta: &Meta,
        so: Vec<u8>,
        secs: Vec<Sec>,
        arch: Arch,
        flat: bool,
        abi: Option<String>,
        dump: bool,
    ) -> Result<Game, String> {
        let mut g_ = Game {
            arch,
            flat,
            abi: if flat { None } else { abi },
            secs,
            so,
            rel: HashMap::new(),
            methods: Vec::new(),
            literals: Vec::new(),
            meta_ver: meta.ver,
            meta_detail: meta.detail.clone(),
            unity: None,
            protected: meta.protected.clone(),
            regs: None,
            classes: Vec::new(),
            usages: HashMap::new(),
            types: None,
            salvage: meta.salvage.clone(),
            sections: Vec::new(),
            failures: Vec::new(),
            cached: false,
        };
        g_.relocs();

        // each assembly's code module starts with a pointer to its name, then the method
        // count and pointer table. Symbols are not needed: the name lives in .rodata as a
        // ".dll" string, and relocations — or, in a dump, the raw pointers — lead to it.
        let mut by_name: HashMap<String, u64> = HashMap::new();
        for sc in g_.string_secs() {
            let d = g_
                .so
                .get(sc.off as usize..(sc.off + sc.size) as usize)
                .unwrap_or_default();
            let mut start = 0;
            for (i, &b) in d.iter().enumerate() {
                if b == 0 {
                    if let Ok(n) = std::str::from_utf8(&d[start..i])
                        && n.ends_with(".dll")
                    {
                        by_name
                            .entry(n.to_string())
                            .or_insert(sc.addr + start as u64);
                    }
                    start = i + 1;
                }
            }
        }
        let name_addrs: HashSet<u64> = by_name.values().copied().collect();
        let mut refs: HashMap<u64, Vec<u64>> = HashMap::new();
        for (&at, &v) in &g_.rel {
            if name_addrs.contains(&v) {
                refs.entry(v).or_default().push(at);
            }
        }
        // stripped/memory-dumped binary: no relocations, the module pointers sit in the image
        if refs.len() < by_name.len() {
            let slots = g_.pointer_slots();
            for &name_addr in &name_addrs {
                if !refs.contains_key(&name_addr)
                    && let Some(&at) = slots.get(&name_addr)
                {
                    refs.entry(name_addr).or_default().push(at);
                }
            }
        }

        let (img, tds, ms) = (
            meta.sec[meta.lay.images],
            meta.sec[TYPEDEFS],
            meta.sec[METHODS],
        );
        let lay = &meta.lay;
        let p = arch.ptr();
        let mut methods = Vec::new();
        let mut modules: Vec<u64> = Vec::new();
        // v24.0/v24.1: one flat method-pointer array for every definition, no modules
        let flat_table = lay.m_method_index.and_then(|_| {
            let total: usize = (0..meta.td_count)
                .map(|t| {
                    let o = tds.0 + t * lay.typedef_rec;
                    u(&meta.md, o + lay.td_method_count, 2) as usize
                })
                .sum();
            let t = g_.find_flat_methods(total);
            if t.is_none() {
                crate::note!(
                    "v{}: the flat method-pointer array was not found; method addresses are missing",
                    meta.detail
                );
            }
            t
        });
        for k in 0..meta.img_count {
            let o = img.0 + k * lay.image_rec;
            let image = meta.s(u(&meta.md, o, 4));
            let (first, count) = (
                u(&meta.md, o + lay.i_first, lay.i_first_w),
                u(&meta.md, o + lay.i_count, lay.i_count_w),
            );
            // how a method of this image resolves to its address: v24.0/24.1 point into
            // the flat array through the method record's own methodIndex; v24.2+ index the
            // image's code-gen module table by the method token
            let module = if flat_table.is_some() {
                None
            } else {
                by_name.get(&image).and_then(|a| refs.get(a)).and_then(|v| {
                    v.iter()
                        .copied()
                        .find(|&m| (1..1 << 20).contains(&g_.read(m + p)))
                })
            };
            if module.is_none() && flat_table.is_none() {
                continue;
            }
            let (n, table) = match module {
                Some(m) => {
                    modules.push(m);
                    (g_.read(m + p), g_.read(m + 2 * p))
                }
                None => (0, flat_table.unwrap()),
            };
            // image k owns typedefs [first, first+count): clamp to what exists — a runtime
            // patch or a corrupt header can claim ranges far past the table
            let end = first.saturating_add(count).min(meta.td_count as u64);
            if first >= meta.td_count as u64 || first + count > meta.td_count as u64 {
                crate::note!(
                    "metadata: image {image:?} claims typedefs [{first}, {}) but only {} exist (clamped)",
                    first + count,
                    meta.td_count
                );
                if first >= meta.td_count as u64 {
                    continue;
                }
            }
            for ty in first..end {
                let o = tds.0 + ty as usize * lay.typedef_rec;
                let (name, ns) = (meta.s(u(&meta.md, o, 4)), meta.s(u(&meta.md, o + 4, 4)));
                let (mstart, mcount) = (
                    u(&meta.md, o + lay.td_method_start, 4),
                    u(&meta.md, o + lay.td_method_count, 2),
                );
                // shortcut: nested types print without their outer class, the link needs the .so type table
                let class = if ns.is_empty() {
                    name
                } else {
                    format!("{ns}.{name}")
                };
                for m in mstart..mstart + mcount {
                    let mo = ms.0 + m as usize * lay.method_rec;
                    // v24.0/v24.1: the record's own methodIndex into the flat array
                    // (-1: no code); v24.2+: the method token (minus 1) into the module table
                    let raw = if let Some(off) = lay.m_method_index {
                        let idx = u(&meta.md, mo + off, 4) as u32 as i32;
                        if idx < 0 {
                            continue;
                        }
                        g_.read(table + idx as u64 * p)
                    } else {
                        let token = u(&meta.md, mo + lay.m_token, 4);
                        let idx = (token & 0xff_ffff).wrapping_sub(1);
                        if idx >= n {
                            continue;
                        }
                        g_.read(table + idx * p)
                    };
                    if raw != 0 {
                        // arm32 method pointers carry the Thumb bit; clear it, remember it
                        let thumb = arch == Arch::Arm32 && raw & 1 == 1;
                        methods.push(Method {
                            addr: raw & !1,
                            image: image.clone(),
                            name: format!("{class}::{}", meta.s(u(&meta.md, mo + lay.m_name, 4))),
                            thumb,
                        });
                    }
                }
            }
        }
        methods.sort_by(|a, b| (a.addr, &a.name).cmp(&(b.addr, &b.name)));
        g_.methods = methods;
        g_.literals = meta.literals.clone();
        if arch == Arch::Arm32 {
            crate::note!(
                "arm32 libil2cpp: method addresses have the Thumb bit cleared (marked 'thumb' in JSON output)"
            );
        }

        // Unity version: the .so's own string, else the metadata version table
        g_.unity = g_
            .unity_string()
            .map(|v| (v.to_string(), false))
            .or_else(|| unity_from_meta(meta.ver, meta.sub).map(|v| (v.to_string(), true)));

        // pre-v27 games reference literals through metadataUsages slots: the registration
        // (for the slot array's address) and the metadata's usage pairs give the mapping
        if dump || meta.ver < 27 {
            g_.regs = g_.find_regs(meta.td_count, &modules, meta.ver < 27);
        }
        if meta.ver < 27 {
            g_.usages = usage_map(&g_, meta);
        }
        if dump {
            // the types table: the registration's, or its own scan when the registration
            // was not found — field names, attrs (static/const) and the offset fallback
            // all need it
            g_.types = g_
                .regs
                .as_ref()
                .map(|r| Types {
                    addr: r.types,
                    count: r.num_types,
                })
                .filter(|t| t.count > 0 && g_.off(t.addr).is_some());
            if g_.types.is_none() {
                g_.types = g_.find_types(meta);
                if g_.types.is_some() {
                    crate::note!(
                        "types table found by its own scan (the metadata registration was not)"
                    );
                }
            }
            g_.classes = dump_classes(&g_, meta);
            // per-section confidence for the tables the dump actually reads
            g_.sections = [
                ("string literals", LITERALS),
                ("string literal data", LITERAL_DATA),
                ("strings", STRINGS),
                ("methods", METHODS),
                ("fields", FIELDS),
                ("generic parameters", GENERIC_PARAMS),
                ("typedefs", TYPEDEFS),
                ("images", meta.lay.images),
            ]
            .iter()
            .map(|(name, i)| SectionInfo {
                name: name.to_string(),
                offset: meta.sec[*i].0,
                size: meta.sec[*i].1,
                count: meta.sec[*i].2,
                clamped: meta.clamped.contains(i),
            })
            .collect();
            // what could not be had — explicit, not silently missing
            if g_.regs.is_none() {
                g_.failures.push(
                    "metadata registration not found: offsets and sizes are computed estimates"
                        .into(),
                );
            }
            if g_.types.is_none() {
                g_.failures
                    .push("types table not found: field types read as type#N".into());
            }
            if g_.classes.is_empty() {
                g_.failures
                    .push("no classes could be read from the metadata".into());
            } else {
                let skipped = meta.td_count.saturating_sub(g_.classes.len());
                if skipped > 0 {
                    g_.failures.push(format!(
                        "{skipped} of {} typedefs skipped (unreadable names: \
                         runtime-patched or corrupt)",
                        meta.td_count
                    ));
                }
            }
        }
        Ok(g_)
    }

    /// The --dump document: everything about the game in one machine-readable JSON —
    /// metadata + Unity version, the diagnostics (protected, failures, salvage, sections,
    /// registrations), the classes with fields, and the method list. This exact shape is
    /// the parsed-dump cache and the diff input.
    pub fn dump_doc(&self) -> serde_json::Value {
        use serde_json::json;
        let (unity, est) = self.unity.clone().unwrap_or(("?".into(), false));
        json!({
            "schema": {"name": "apkscope.il2cpp.dump", "version": 1},
            "metadata_version": self.meta_ver,
            "metadata_version_detail": self.meta_detail,
            "unity": unity,
            "unity_estimated": est,
            "arch": self.arch.name(),
            "abi": self.abi,
            "flat_dump": self.flat,
            "protected": self.protected,
            "failures": self.failures,
            "salvage": self.salvage,
            "sections": self.sections.iter().map(|x| json!({
                "name": x.name,
                "offset": x.offset,
                "size": x.size,
                "count": x.count,
                "state": if x.clamped { "clamped" } else { "ok" },
            })).collect::<Vec<_>>(),
            "registrations": {
                "metadata": self.regs.as_ref().map(|r| format!("0x{:x}", r.addr)),
                "code_gen_modules": self
                    .regs
                    .as_ref()
                    .filter(|r| r.code_gen_modules != 0)
                    .map(|r| format!("0x{:x}", r.code_gen_modules)),
                "types": self.types_table().map(|a| format!("0x{:x}", a)),
            },
            "classes": self.classes.iter().map(|c| json!({
                "image": c.image,
                "name": c.name,
                "type_def_index": c.index,
                "token": c.token,
                "valuetype": c.valuetype,
                "enum_type": c.enum_type,
                "parent": c.parent,
                "size": c.size,
                "size_computed": c.size_computed,
                "offsets": c.offsets,
                "obfuscated": c.obfuscated,
                "fields": c.fields.iter().map(|f| json!({
                    "name": f.name,
                    "type": f.type_name,
                    "offset": f.offset,
                    "token": f.token,
                    "static": f.static_,
                    "const": f.const_,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "methods": self.methods.iter().map(|m| {
                let shared = self.methods.iter().filter(|x| x.addr == m.addr).count() - 1;
                json!({
                    "method": m.name,
                    "image": m.image,
                    "addr": format!("0x{:x}", m.addr),
                    "thumb": m.thumb,
                    "empty": self.method_empty(m),
                    "shared_bodies": shared,
                })
            }).collect::<Vec<_>>(),
            "literals": self.literals,
        })
    }

    /// Rehydrate a cached dump document (dump_doc's shape, via the on-disk cache) into a
    /// Game: classes, methods, literals and diagnostics — enough to serve --dump,
    /// --field, --type, --literals and the method listing without re-parsing anything.
    /// Queries that need the code bypass the cache.
    pub fn from_cache(doc: &serde_json::Value) -> Result<Game, String> {
        let str = |v: &serde_json::Value, k: &str| v[k].as_str().map(str::to_string);
        let arch = match str(doc, "arch").as_deref() {
            Some("arm64-v8a") => Arch::Arm64,
            Some("armeabi-v7a") => Arch::Arm32,
            _ => return Err("cache: no arch".into()),
        };
        let methods = doc["methods"]
            .as_array()
            .ok_or("cache: no methods")?
            .iter()
            .map(|m| Method {
                addr: m["addr"]
                    .as_str()
                    .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                    .unwrap_or(0),
                image: m["image"].as_str().unwrap_or_default().to_string(),
                name: m["method"].as_str().unwrap_or_default().to_string(),
                thumb: m["thumb"].as_bool().unwrap_or(false),
            })
            .collect();
        let classes = doc["classes"]
            .as_array()
            .ok_or("cache: no classes")?
            .iter()
            .map(|c| ClassDef {
                image: c["image"].as_str().unwrap_or_default().to_string(),
                name: c["name"].as_str().unwrap_or_default().to_string(),
                index: c["type_def_index"].as_u64().unwrap_or_default() as u32,
                token: c["token"].as_u64().unwrap_or_default() as u32,
                valuetype: c["valuetype"].as_bool().unwrap_or(false),
                enum_type: str(c, "enum_type"),
                parent: str(c, "parent"),
                size: c["size"].as_i64(),
                size_computed: c["size_computed"].as_bool().unwrap_or(false),
                offsets: match c["offsets"].as_str() {
                    Some("binary") => "binary",
                    Some("computed") => "computed",
                    _ => "",
                },
                obfuscated: str(c, "obfuscated"),
                fields: c["fields"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|f| FieldDef {
                                name: f["name"].as_str().unwrap_or_default().to_string(),
                                type_name: f["type"].as_str().unwrap_or_default().to_string(),
                                offset: f["offset"].as_i64(),
                                token: f["token"].as_u64().unwrap_or_default() as u32,
                                static_: f["static"].as_bool().unwrap_or(false),
                                const_: f["const"].as_bool().unwrap_or(false),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            })
            .collect();
        let sections = doc["sections"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|x| SectionInfo {
                        name: x["name"].as_str().unwrap_or_default().to_string(),
                        offset: x["offset"].as_u64().unwrap_or_default() as usize,
                        size: x["size"].as_u64().unwrap_or_default() as usize,
                        count: x["count"].as_u64().unwrap_or_default() as usize,
                        clamped: x["state"].as_str() == Some("clamped"),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut game = Game {
            so: Vec::new(),
            secs: Vec::new(),
            arch,
            flat: doc["flat_dump"].as_bool().unwrap_or(false),
            abi: str(doc, "abi"),
            rel: HashMap::new(),
            methods,
            literals: doc["literals"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            meta_ver: doc["metadata_version"].as_u64().unwrap_or_default() as u32,
            meta_detail: str(doc, "metadata_version_detail").unwrap_or_default(),
            unity: doc["unity"].as_str().map(|u| {
                (
                    u.to_string(),
                    doc["unity_estimated"].as_bool().unwrap_or(false),
                )
            }),
            protected: str(doc, "protected"),
            regs: None,
            classes,
            usages: HashMap::new(),
            types: None,
            salvage: doc["salvage"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            sections,
            failures: doc["failures"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            cached: true,
        };
        // registrations are display-only in a cached game (no binary to read)
        if let Some(r) = doc["registrations"]["metadata"].as_str() {
            let addr = u64::from_str_radix(r.trim_start_matches("0x"), 16).unwrap_or(0);
            game.regs = Some(Regs {
                addr,
                code_gen_modules: doc["registrations"]["code_gen_modules"]
                    .as_str()
                    .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                    .unwrap_or(0),
                metadata_usages: 0,
                types: 0,
                num_types: 0,
                field_offsets: 0,
                sizes: 0,
            });
        }
        Ok(game)
    }

    /// The version string baked into libil2cpp.so ("2022.3.16f1"); first plausible match.
    fn unity_string(&self) -> Option<String> {
        for sc in self.string_secs() {
            let d = self
                .so
                .get(sc.off as usize..(sc.off + sc.size) as usize)
                .unwrap_or_default();
            let mut start = 0;
            for (i, &b) in d.iter().enumerate() {
                if b == 0 {
                    if let Ok(n) = std::str::from_utf8(&d[start..i])
                        && parse_unity_version(n).is_some()
                    {
                        return Some(n.to_string());
                    }
                    start = i + 1;
                }
            }
        }
        None
    }

    /// Sections that hold the metadata's strings: read-only, not executable — or everything,
    /// in a flat dump (there is no way to tell them apart).
    fn string_secs(&self) -> impl Iterator<Item = &Sec> {
        self.secs
            .iter()
            .filter(|s| self.flat || (s.ty == 1 && s.flags & 5 == 0 && s.addr != 0))
    }

    fn data_secs(&self) -> impl Iterator<Item = &Sec> {
        self.secs.iter().filter(|s| {
            self.flat || (s.ty == 1 && s.flags & 2 != 0 && s.flags & 4 == 0 && s.addr != 0)
        })
    }

    /// One pass over the data sections: every pointer-sized value and where it is stored
    /// (the signature scan for module structs in stripped binaries).
    fn pointer_slots(&self) -> HashMap<u64, u64> {
        let p = self.arch.ptr() as usize;
        let mut slots = HashMap::new();
        for sc in self.data_secs() {
            let d = self
                .so
                .get(sc.off as usize..(sc.off + sc.size) as usize)
                .unwrap_or_default();
            for o in (0..d.len().saturating_sub(p - 1)).step_by(p) {
                let v = u(d, o, p);
                if v != 0 {
                    slots.entry(v).or_insert(sc.addr + o as u64);
                }
            }
        }
        slots
    }

    /// Locate Il2CppMetadataRegistration by signature: in the data sections, find a slot
    /// holding the type-definition count, followed by the sizes array and preceded by the
    /// field-offsets and types arrays (all native slots). The code-gen module array —
    /// the tail of Il2CppCodeRegistration — is the run of pointers to known modules.
    /// `want_usages` (pre-v27): also read the metadataUsages slot array that follows.
    fn find_regs(&self, td_count: usize, modules: &[u64], want_usages: bool) -> Option<Regs> {
        let p = self.arch.ptr();
        let mut x = None;
        'scan: for sc in self.data_secs() {
            let d = self
                .so
                .get(sc.off as usize..(sc.off + sc.size) as usize)
                .unwrap_or_default();
            for o in (0..d.len().saturating_sub(p as usize - 1)).step_by(p as usize) {
                let v = u(d, o, p as usize);
                if v != td_count as u64 {
                    continue;
                }
                let at = sc.addr + o as u64;
                // [types count, types ptr, ..., fieldOffsets, | tds count | tds ptr, ...]
                let tds = self.read(at + p);
                let Some(tds_off) = self.off(tds) else {
                    continue;
                };
                let first_sizes = self.read(tds);
                let (i_size, n_size) = match self.off(first_sizes) {
                    Some(so) => (u(&self.so, so, 4) as i64, u(&self.so, so + 4, 4) as i64),
                    None => continue,
                };
                if i_size <= 0 || n_size < 0 || i_size > 0x100_0000 || n_size > 0x100_0000 {
                    continue;
                }
                let (field_offsets, num_types, types) = (
                    self.read(at - p),
                    self.read(at - 6 * p),
                    self.read(at - 5 * p),
                );
                let sane = |a: u64| self.off(a).is_some();
                if !sane(field_offsets)
                    || !sane(types)
                    || !sane(self.read(types))
                    || !(td_count as u64..=td_count as u64 * 64).contains(&num_types)
                    || tds_off == 0
                {
                    continue;
                }
                x = Some((at, types, num_types, field_offsets, tds));
                break 'scan;
            }
        }
        let (at, types, num_types, field_offsets, sizes) = x?;
        let mut regs = Regs {
            addr: at - 12 * p,
            code_gen_modules: 0,
            metadata_usages: 0,
            types,
            num_types,
            field_offsets,
            sizes,
        };
        // pre-v27: metadataUsagesCount / metadataUsages follow the sizes array in the struct
        if want_usages {
            let (c, m) = (self.read(at + 2 * p), self.read(at + 3 * p));
            if c > 0 && c < 0x100_0000 && self.off(m).is_some() {
                regs.metadata_usages = m;
            }
        }
        // codeGenModules: a run of slots pointing at the modules we resolved
        let known: std::collections::HashSet<u64> = modules.iter().copied().collect();
        let p = p as usize;
        let mut best = (0usize, 0u64); // (run length, start address)
        for sc in self.data_secs() {
            let d = self
                .so
                .get(sc.off as usize..(sc.off + sc.size) as usize)
                .unwrap_or_default();
            let (mut run, mut start) = (0usize, 0u64);
            for o in (0..d.len().saturating_sub(p - 1)).step_by(p) {
                if known.contains(&u(d, o, p)) {
                    if run == 0 {
                        start = sc.addr + o as u64;
                    }
                    run += 1;
                } else {
                    if run > best.0 {
                        best = (run, start);
                    }
                    run = 0;
                }
            }
            if run > best.0 {
                best = (run, start);
            }
        }
        if best.0 >= 4 {
            regs.code_gen_modules = best.1;
        }
        Some(regs)
    }

    /// v24.0/v24.1 games have no per-assembly code modules: Il2CppCodeRegistration starts
    /// with (methodPointerCount, methodPointers) — one flat array for every method
    /// definition, and each method record carries its index into it. Found by the count /
    /// table pair (the count is the total number of method definitions), else — a stripped
    /// dump may lose the count slot — by the longest run of code pointers.
    fn find_flat_methods(&self, total: usize) -> Option<u64> {
        if total == 0 {
            return None;
        }
        let p = self.arch.ptr() as usize;
        let code_ptr = |v: u64| {
            v != 0
                && self.off(v).is_some()
                && (self.flat
                    || self
                        .secs
                        .iter()
                        .any(|s| s.flags & 4 != 0 && (s.addr..s.addr + s.size).contains(&v)))
        };
        let reads_code = |table: u64, total: usize| {
            (0..total).all(|k| {
                let v = self.read(table + k as u64 * p as u64);
                v == 0 || code_ptr(v)
            })
        };
        for sc in self.data_secs() {
            let d = self
                .so
                .get(sc.off as usize..(sc.off + sc.size) as usize)
                .unwrap_or_default();
            for o in (0..d.len().saturating_sub(2 * p - 1)).step_by(p) {
                let (count, ptr) = (u(d, o, p), u(d, o + p, p));
                if count == total as u64 && code_ptr(ptr) && reads_code(ptr, total) {
                    return Some(ptr);
                }
            }
        }
        // fallback: the longest run of code pointers (or zeros between them)
        let mut best = (0usize, 0u64);
        for sc in self.data_secs() {
            let d = self
                .so
                .get(sc.off as usize..(sc.off + sc.size) as usize)
                .unwrap_or_default();
            let (mut run, mut start) = (0usize, 0u64);
            for o in (0..d.len().saturating_sub(p - 1)).step_by(p) {
                let v = u(d, o, p);
                if v == 0 || code_ptr(v) {
                    if run == 0 {
                        start = sc.addr + o as u64;
                    }
                    run += 1;
                } else {
                    if run > best.0 {
                        best = (run, start);
                    }
                    run = 0;
                }
            }
            if run > best.0 {
                best = (run, start);
            }
        }
        (best.0 >= total).then_some(best.1)
    }

    /// The Il2CppType table located on its own, when the metadata registration was not
    /// found: the longest run of pointers to Il2CppType structs ({data, bits} whose type
    /// byte is a real il2cpp type kind), validated by the typedefs' own byval indices —
    /// types[byval(t)] must point back at typedef t for class/valuetype entries.
    fn find_types(&self, meta: &Meta) -> Option<Types> {
        let p = self.arch.ptr() as usize;
        let tds = meta.sec[TYPEDEFS];
        // (byval type index, typedef index) samples
        let samples: Vec<(u64, u64)> = (0..meta.td_count as u64)
            .map(|t| {
                let o = tds.0 + t as usize * meta.lay.typedef_rec;
                (u(&meta.md, o + meta.lay.td_byval, 4), t)
            })
            .filter(|(b, _)| *b != 0xffff_ffff)
            .take(4096)
            .collect();
        let sane_bits = |tp: u64| -> Option<u32> {
            let o = self.off(tp)?;
            let bits = u(&self.so, o + p, 4) as u32;
            (1..=0x1e).contains(&((bits >> 16) & 0xff)).then_some(bits)
        };
        let validate = |start: u64, run: u64| -> bool {
            if run < 4 || samples.is_empty() {
                return false;
            }
            let mut hit = 0;
            let mut seen = 0;
            for &(byval, td) in &samples {
                if byval >= run {
                    continue;
                }
                seen += 1;
                let tp = self.read(start + byval * p as u64);
                if let Some(bits) = sane_bits(tp)
                    && matches!((bits >> 16) & 0xff, 0x11 | 0x12)
                    && self.read(tp) == td
                {
                    hit += 1;
                }
            }
            seen > 0 && hit * 10 >= seen * 8 // >= 80% of the samples that fall inside
        };
        let mut best: Option<(u64, u64)> = None;
        for sc in self.data_secs() {
            let d = self
                .so
                .get(sc.off as usize..(sc.off + sc.size) as usize)
                .unwrap_or_default();
            let (mut run, mut start) = (0u64, 0u64);
            let flush = |run: u64, start: u64, best: &mut Option<(u64, u64)>| {
                if run > best.map_or(0, |b| b.1) && validate(start, run) {
                    *best = Some((start, run));
                }
            };
            for o in (0..d.len().saturating_sub(p - 1)).step_by(p) {
                let addr = sc.addr + o as u64;
                let v = self.read(addr);
                if v != 0 && sane_bits(v).is_some() {
                    if run == 0 {
                        start = addr;
                    }
                    run += 1;
                } else {
                    flush(run, start, &mut best);
                    run = 0;
                }
            }
            flush(run, start, &mut best);
        }
        best.map(|(addr, count)| Types { addr, count })
    }

    /// The Il2CppType struct at a types-table index: (its data word, its bits word).
    fn type_at(&self, idx: u64) -> Option<(u64, u32)> {
        let t = self.types?;
        if idx >= t.count {
            return None;
        }
        let tp = self.read(t.addr + idx * self.arch.ptr());
        let o = self.off(tp)?;
        Some((
            self.read(tp),
            u(&self.so, o + self.arch.ptr() as usize, 4) as u32,
        ))
    }

    /// The types table's address, when one was found (registration or scan).
    pub fn types_table(&self) -> Option<u64> {
        self.types.map(|t| t.addr)
    }

    fn relocs(&mut self) {
        match self.arch {
            Arch::Arm64 => {
                for sc in self.secs.iter().filter(|x| x.ty == 4) {
                    for k in 0..sc.size / 24 {
                        let o = (sc.off + k * 24) as usize;
                        if u(&self.so, o + 8, 4) == 1027 {
                            // R_AARCH64_RELATIVE
                            self.rel.insert(u(&self.so, o, 8), u(&self.so, o + 16, 8));
                        }
                    }
                }
            }
            Arch::Arm32 => {
                for sc in self.secs.iter().filter(|x| x.ty == 9) {
                    for k in 0..sc.size / 8 {
                        let o = (sc.off + k * 8) as usize;
                        let at = u(&self.so, o, 4);
                        if u(&self.so, o + 4, 4) & 0xff == 23
                            && let Some(fo) = self.off(at)
                        {
                            // R_ARM_RELATIVE: the addend is the value in place
                            self.rel.insert(at, u(&self.so, fo, 4));
                        }
                    }
                }
            }
        }
    }

    fn off(&self, addr: u64) -> Option<usize> {
        if self.flat {
            // a dumped image: addresses are file offsets
            return (addr < self.so.len() as u64).then_some(addr as usize);
        }
        self.secs
            .iter()
            .find(|s| s.ty != 8 && s.addr != 0 && (s.addr..s.addr + s.size).contains(&addr))
            .map(|s| (addr - s.addr + s.off) as usize)
    }

    /// pointer-sized value at `addr` as the loader leaves it (relocated pointers included)
    fn read(&self, addr: u64) -> u64 {
        self.rel.get(&addr).copied().unwrap_or_else(|| {
            self.off(addr)
                .map_or(0, |o| u(&self.so, o, self.arch.ptr() as usize))
        })
    }

    /// The method holding `addr`, and how many others share that body.
    pub fn method_at(&self, addr: u64) -> Option<(&Method, usize)> {
        let i = self
            .methods
            .partition_point(|m| m.addr <= addr)
            .checked_sub(1)?;
        let start = self.methods[i].addr;
        let first = self.methods.partition_point(|m| m.addr < start);
        Some((&self.methods[first], i - first))
    }

    /// The literal a metadata slot holds: v27+ slots start as the lazy
    /// (kind<<29)|(index<<1)|1 pattern; pre-27 games reference literals through the
    /// metadataUsages slots, mapped from the metadata's usage pairs instead.
    fn lit_slot(&self, slot: u64) -> Option<usize> {
        literal_index(self.read(slot))
            .filter(|&k| k < self.literals.len())
            .or_else(|| {
                self.usages
                    .get(&slot)
                    .copied()
                    .filter(|&k| k < self.literals.len())
            })
    }

    /// String literals and direct calls in `[from, to)`. On arm32 the mode (ARM/Thumb)
    /// of the calling method must be passed; arm64 ignores it.
    pub fn scan(&self, from: u64, to: u64, thumb: bool) -> (Vec<LitHit>, Vec<CallHit>) {
        match self.arch {
            Arch::Arm64 => self.scan64(from, to),
            Arch::Arm32 if thumb => self.scan_thumb(from, to),
            Arch::Arm32 => self.scan_arm(from, to),
        }
    }

    fn code_words(&self, from: u64, to: u64) -> Option<Vec<u32>> {
        let o = self.off(from)?;
        let end = (o + (to - from) as usize).min(self.so.len());
        let code = self.so.get(o..end).unwrap_or_default();
        Some(
            code.as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect(),
        )
    }

    fn scan64(&self, from: u64, to: u64) -> (Vec<LitHit>, Vec<CallHit>) {
        let (mut lits, mut calls) = (Vec::new(), Vec::new());
        let Some(w) = self.code_words(from, to) else {
            return (lits, calls);
        };
        for (i, &x) in w.iter().enumerate() {
            let pc = from + i as u64 * 4;
            if let Some(page) = adrp_page(pc, x) {
                let rd = x & 31;
                // the matching 64-bit load from that page, usually a few instructions later
                let Some(&ld) = w[i + 1..w.len().min(i + 16)]
                    .iter()
                    .find(|&&y| y & 0xffc0_0000 == 0xf940_0000 && (y >> 5) & 31 == rd)
                else {
                    continue;
                };
                let at = page + ((ld as u64 >> 10) & 0xfff) * 8;
                // a GOT entry holding the slot's address, or the slot itself
                let slot = self.rel.get(&at).copied().unwrap_or(at);
                if let Some(k) = self.lit_slot(slot) {
                    lits.push((pc, k));
                }
            } else if x & 0xfc00_0000 == 0x9400_0000 {
                let imm = ((x & 0x3ff_ffff) as i64) << 38 >> 36;
                calls.push((pc, pc.wrapping_add(imm as u64)));
            }
        }
        (lits, calls)
    }

    /// armv7 ARM mode: PC-relative literal pool loads, MOVW/MOVT built indices, direct calls.
    fn scan_arm(&self, from: u64, to: u64) -> (Vec<LitHit>, Vec<CallHit>) {
        let (mut lits, mut calls) = (Vec::new(), Vec::new());
        let Some(w) = self.code_words(from, to) else {
            return (lits, calls);
        };
        let mut movw: [Option<u32>; 16] = [None; 16];
        for (i, &x) in w.iter().enumerate() {
            let pc = from + i as u64 * 4;
            if x & 0x0f7f_0000 == 0x051f_0000 {
                // LDR rD, [pc, #imm]: the pool word holds the metadata slot's address
                let imm = x & 0xfff;
                let at = if x & 0x0080_0000 != 0 {
                    ((pc + 8) & !3) + imm as u64
                } else {
                    ((pc + 8) & !3).wrapping_sub(imm as u64)
                };
                let slot = self.read(at);
                if let Some(k) = self.lit_slot(slot) {
                    lits.push((pc, k));
                }
            } else if x & 0x0fe0_0000 == 0x0300_0000 {
                // MOVW rD, #imm16: a later MOVT completes the index
                movw[((x >> 12) & 0xf) as usize] = Some((x >> 4) & 0xf000 | x & 0xfff);
            } else if x & 0x0fe0_0000 == 0x0340_0000 {
                let lo = movw[((x >> 12) & 0xf) as usize].take();
                if let Some(lo) = lo {
                    let hi = (x >> 4) & 0xf000 | x & 0xfff;
                    if let Some(k) =
                        literal_index(((hi << 16) | lo) as u64).filter(|&k| k < self.literals.len())
                    {
                        lits.push((pc, k));
                    }
                }
            } else if x & 0x0e00_0000 == 0x0a00_0000 {
                let imm = ((x & 0xff_ffff) << 8) as i32 >> 8;
                calls.push((pc, pc.wrapping_add(8 + imm as i64 as u64 * 4)));
            }
        }
        (lits, calls)
    }

    /// armv7 Thumb: LDR literal (16-bit), MOVW/MOVT (32-bit), BL pairs.
    fn scan_thumb(&self, from: u64, to: u64) -> (Vec<LitHit>, Vec<CallHit>) {
        let (mut lits, mut calls) = (Vec::new(), Vec::new());
        let Some(o) = self.off(from) else {
            return (lits, calls);
        };
        let end = (o + (to - from) as usize).min(self.so.len());
        let code = self.so.get(o..end).unwrap_or_default();
        let h: Vec<u16> = code
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let mut movw: HashMap<u8, (u64, u64)> = HashMap::new(); // rd -> (pc, imm16)
        let mut i = 0;
        while i < h.len() {
            let pc = from + i as u64 * 2;
            let x = h[i];
            if x & 0xf800 == 0xf000 && i + 1 < h.len() && h[i + 1] & 0xd000 == 0xd000 {
                // BL pair: S + I1/I2 (from J1/J2) + imm10 + imm11, all times 4
                let s = ((x >> 10) & 1) as i64;
                let (j1, j2) = ((h[i + 1] >> 13) & 1, (h[i + 1] >> 11) & 1);
                let i1 = (!(j1 as i64 ^ s)) & 1;
                let i2 = (!(j2 as i64 ^ s)) & 1;
                let imm = (s << 24)
                    | (i1 << 23)
                    | (i2 << 22)
                    | (((x & 0x3ff) as i64) << 12)
                    | (((h[i + 1] & 0x7ff) as i64) << 1);
                let imm = if imm >= 1 << 24 { imm - (1 << 25) } else { imm };
                calls.push((pc, pc.wrapping_add(4 + imm as u64)));
                i += 2;
                continue;
            }
            if (x & 0xfbf0 == 0xf240 || x & 0xfbf0 == 0xf2c0)
                && let Some(&hw2) = h.get(i + 1)
            {
                let rd = ((hw2 >> 8) & 7) as u8;
                let imm = ((x >> 10 & 1) as u64) << 11
                    | ((x & 0xf) as u64) << 12
                    | ((hw2 >> 12 & 0x7) as u64) << 8
                    | (hw2 & 0xff) as u64;
                if x & 0xfbf0 == 0xf240 {
                    movw.insert(rd, (pc, imm));
                } else if let Some((wpc, lo)) = movw.remove(&rd)
                    && let Some(k) =
                        literal_index((imm << 16) | lo).filter(|&k| k < self.literals.len())
                {
                    lits.push((wpc, k));
                }
                i += 2;
                continue;
            }
            if x & 0xf800 == 0x4800 {
                // LDR rD, [pc, #imm8*4]: the pool word holds the metadata slot's address
                let at = ((pc + 4) & !3) + (x & 0xff) as u64 * 4;
                let slot = self.read(at);
                if let Some(k) = self.lit_slot(slot) {
                    lits.push((pc, k));
                }
            }
            i += 1;
        }
        (lits, calls)
    }

    /// Every string-literal use in the game code. arm32 runs both decoders (ARM and Thumb
    /// code live side by side in one lib); arm64 has one.
    pub fn literal_uses(&self) -> Vec<(u64, usize)> {
        let mut out = Vec::new();
        for s in self.secs.iter().filter(|s| s.flags & 4 != 0) {
            let (a, b) = (s.addr, s.addr + s.size);
            if self.arch == Arch::Arm64 {
                out.extend(self.scan64(a, b).0);
            } else {
                out.extend(self.scan_arm(a, b).0);
                out.extend(self.scan_thumb(a, b).0);
            }
        }
        out
    }

    /// A method whose body is an immediate return (or padding): no logic worth a signature
    /// or a hook. Marked `[empty]` in listings and `empty` in JSON.
    pub fn method_empty(&self, m: &Method) -> bool {
        let Some(o) = self.off(m.addr) else {
            return false;
        };
        let d = self
            .so
            .get(o..(o + 8).min(self.so.len()))
            .unwrap_or_default();
        if d.is_empty() || d.iter().all(|&b| b == 0) {
            return true;
        }
        match (self.arch, m.thumb) {
            (Arch::Arm64, _) => d.len() >= 4 && d[..4] == [0xc0, 0x03, 0x5f, 0xd6], // ret
            (Arch::Arm32, true) => d.len() >= 2 && d[..2] == [0x70, 0x47],          // bx lr
            (Arch::Arm32, false) => d.len() >= 4 && d[..4] == [0x1e, 0xff, 0x2f, 0xe1], // bx lr
        }
    }

    /// End of the method body starting at `addr` (the next method's start, capped).
    pub fn end_of(&self, addr: u64) -> u64 {
        let i = self.methods.partition_point(|m| m.addr <= addr);
        self.methods
            .get(i)
            .map_or(addr + 0x1000, |m| m.addr)
            .min(addr + 0x10000)
    }

    /// An array-of-bytes signature for a method: its first `len` bytes with immediates
    /// (and relocated words) masked as `??`, for external memory scanners.
    pub fn aob(&self, m: &Method, len: usize) -> Option<String> {
        let end = self.end_of(m.addr);
        let len = len.min((end - m.addr) as usize);
        let o = self.off(m.addr)?;
        let code = self.so.get(o..o + len).unwrap_or_default().to_vec();
        let mut mask = vec![false; code.len()];
        let rel_word = |at: u64| self.rel.contains_key(&at);
        match self.arch {
            Arch::Arm64 => {
                for (i, c) in code.as_chunks::<4>().0.iter().enumerate() {
                    let x = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                    let at = m.addr + i as u64 * 4;
                    let wm = if rel_word(at) {
                        0xffff_ffff
                    } else {
                        arm64_imm_mask(x)
                    };
                    mask_word(&mut mask, i * 4, wm);
                }
            }
            Arch::Arm32 if !m.thumb => {
                for (i, c) in code.as_chunks::<4>().0.iter().enumerate() {
                    let x = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                    let at = m.addr + i as u64 * 4;
                    let wm = if rel_word(at) {
                        0xffff_ffff
                    } else {
                        arm_imm_mask(x)
                    };
                    mask_word(&mut mask, i * 4, wm);
                }
            }
            Arch::Arm32 => {
                let h: Vec<u16> = code
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let mut i = 0;
                while i < h.len() {
                    let x = h[i];
                    // 32-bit Thumb instructions start with 0xE800-0xFFFF
                    if x >= 0xe800 && i + 1 < h.len() {
                        let (m0, m1) = thumb_mask32(x, h[i + 1]);
                        mask_hw(&mut mask, i, m0);
                        mask_hw(&mut mask, i + 1, m1);
                        i += 2;
                    } else {
                        mask_hw(&mut mask, i, thumb_mask16(x));
                        i += 1;
                    }
                }
            }
        }
        Some(
            code.iter()
                .enumerate()
                .map(|(i, &b)| {
                    if mask[i] {
                        "??".to_string()
                    } else {
                        format!("{b:02X}")
                    }
                })
                .collect::<Vec<_>>()
                .join(" "),
        )
    }
}

/// One --aob entry after deduplication: every method that resolves to the same signature
/// (identical code folding shares one body) joins the same row.
pub struct AobSig {
    pub methods: Vec<String>,
    pub image: String,
    pub addr: u64,
    pub thumb: bool,
    pub empty: bool,
    pub pattern: String,
}

impl Game {
    /// The --aob rows: masked signatures per method, filtered by class / method /
    /// namespace text, deduplicated by (address, pattern) — methods sharing one code
    /// body share a signature — and marked thumb / empty.
    pub fn aob_sigs(&self, len: usize, filter: Option<&str>) -> Vec<AobSig> {
        let want = |m: &Method| {
            filter.is_none_or(|f| {
                m.name.to_lowercase().contains(&f.to_lowercase())
                    || m.image.to_lowercase().contains(&f.to_lowercase())
            })
        };
        let mut rows: Vec<AobSig> = Vec::new();
        let mut by_key: HashMap<(u64, String), usize> = HashMap::new();
        for m in &self.methods {
            if !want(m) {
                continue;
            }
            let Some(pattern) = self.aob(m, len) else {
                continue;
            };
            let key = (m.addr, pattern.clone());
            match by_key.get(&key) {
                Some(&i) => rows[i].methods.push(m.name.clone()),
                None => {
                    by_key.insert(key, rows.len());
                    rows.push(AobSig {
                        methods: vec![m.name.clone()],
                        image: m.image.clone(),
                        addr: m.addr,
                        thumb: m.thumb,
                        empty: self.method_empty(m),
                        pattern,
                    });
                }
            }
        }
        rows
    }

    /// The default text line of one --aob row.
    pub fn aob_line(&self, r: &AobSig) -> String {
        let marks = format!(
            "{}{}{}",
            if r.thumb { "  [thumb]" } else { "" },
            if r.empty { "  [empty]" } else { "" },
            if r.methods.len() > 1 {
                format!("  (+{} share this code)", r.methods.len() - 1)
            } else {
                String::new()
            }
        );
        format!(
            "0x{:x}  {}  {}{marks}  {}",
            r.addr, r.image, r.methods[0], r.pattern
        )
    }

    /// The CSV export of --aob rows (addr,mode,methods,image,empty,aob).
    pub fn aob_csv(&self, sigs: &[AobSig]) -> String {
        let mut out = String::from("addr,mode,methods,image,empty,aob\n");
        for r in sigs {
            out.push_str(&format!(
                "0x{:x},{},{},\"{}\",{},\"{}\"\n",
                r.addr,
                match self.arch {
                    Arch::Arm64 => "arm64",
                    Arch::Arm32 if r.thumb => "thumb",
                    Arch::Arm32 => "arm",
                },
                r.methods
                    .iter()
                    .map(|m| m.replace(',', ";"))
                    .collect::<Vec<_>>()
                    .join(" | "),
                r.image,
                r.empty,
                r.pattern.replace('"', "\"\"")
            ));
        }
        out
    }

    /// A C header table of --aob rows: one (sig, mask) byte pair per signature, a struct
    /// array indexing them, mask 0x00 = wildcard.
    pub fn aob_cpp(&self, sigs: &[AobSig]) -> String {
        let (unity, _) = self.unity.clone().unwrap_or(("?".into(), false));
        let mut out = format!(
            "// apkscope il2cpp AOB signatures — metadata v{}, unity {unity}, {}\n",
            self.meta_detail,
            self.arch.name()
        );
        out.push_str("// mask 0xFF = the byte must match, 0x00 = wildcard (?? in the text form)\n");
        out.push_str("typedef struct { const char *name; const unsigned char *sig, *mask; unsigned len; unsigned long addr; } aob_sig_t;\n");
        out.push_str("static const aob_sig_t AOB[] = {\n");
        let mut bodies = String::new();
        for r in sigs {
            let label: String = r.methods[0]
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let mut sig = format!("static const unsigned char sig_{label}[] = {{");
            let mut mask = format!("static const unsigned char mask_{label}[] = {{");
            for part in r.pattern.split(' ') {
                if part == "??" {
                    sig.push_str("0x00,");
                    mask.push_str("0x00,");
                } else {
                    sig.push_str(&format!("0x{part},"));
                    mask.push_str("0xFF,");
                }
            }
            bodies.push_str(&format!(
                "{sig}}};\nstatic const unsigned char mask_{label}[] = {{{mask}}};\n",
                sig = sig.trim_end_matches(','),
                mask = mask.trim_end_matches(','),
            ));
            out.push_str(&format!(
                "    {{ \"{}\", sig_{label}, mask_{label}, {}, 0x{:x} }},\n",
                r.methods.join(" | "),
                r.pattern.split(' ').count(),
                r.addr
            ));
        }
        out.push_str("};\n");
        out.push_str(&bodies);
        out
    }

    /// A C# table of --aob rows: Sig/Mask byte and bool arrays per signature.
    pub fn aob_cs(&self, sigs: &[AobSig]) -> String {
        let (unity, _) = self.unity.clone().unwrap_or(("?".into(), false));
        let mut out = format!(
            "// apkscope il2cpp AOB signatures — metadata v{}, unity {unity}, {}\n",
            self.meta_detail,
            self.arch.name()
        );
        out.push_str("// Mask[i] = false: Sig[i] is a wildcard\n");
        out.push_str("public static class Aob {\n");
        for r in sigs {
            let label: String = r.methods[0]
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let mut sig = String::from("new byte[] {");
            let mut mask = String::from("new bool[] {");
            for part in r.pattern.split(' ') {
                if part == "??" {
                    sig.push_str("0x00,");
                    mask.push_str("false,");
                } else {
                    sig.push_str(&format!("0x{part},"));
                    mask.push_str("true,");
                }
            }
            out.push_str(&format!(
                "    public const string {}_Name = \"{}\"; // 0x{:x}\n    public static readonly byte[] {label}_Sig = {}}};\n    public static readonly bool[] {label}_Mask = {}}};\n",
                label.to_uppercase(),
                r.methods.join(" | "),
                r.addr,
                sig.trim_end_matches(','),
                mask.trim_end_matches(',')
            ));
        }
        out.push_str("}\n");
        out
    }
}

fn mask_word(mask: &mut [bool], byte: usize, wm: u32) {
    for b in 0..4 {
        if byte + b < mask.len() {
            // a byte is wildcarded when any of its bits is masked
            mask[byte + b] |= (wm >> (8 * b)) & 0xff != 0;
        }
    }
}

fn mask_hw(mask: &mut [bool], hw: usize, m: u16) {
    for b in 0..2 {
        if hw * 2 + b < mask.len() {
            mask[hw * 2 + b] |= (m >> (8 * b)) & 0xff != 0;
        }
    }
}

/// arm64: wildcard the immediate of every instruction class that encodes one; registers
/// and opcodes stay literal.
fn arm64_imm_mask(x: u32) -> u32 {
    if x & 0x9f00_0000 == 0x9000_0000 {
        0x60ff_ffe0 // adrp imm
    } else if x & 0x7f80_0000 == 0x5280_0000 || x & 0x7f80_0000 == 0x7280_0000 {
        0x007f_fffe // movz/movk imm16+hw
    } else if x & 0x7c00_0000 == 0x1400_0000 {
        0x03ff_ffff // b/bl imm26
    } else if (x & 0x7f00_0000 == 0x3400_0000) // cbz/cbnz imm19
        || (x & 0x7f00_0000 == 0x3600_0000) // tbz/tbnz imm14+bit40
        || (x & 0x9f00_0000 == 0x1000_0000) // adr imm
        || (x & 0xff00_0000 == 0x5800_0000)
    // ldr literal imm19
    {
        0x00ff_ffe0
    } else {
        0
    }
}

/// armv7 ARM mode: MOVW/MOVT, B/BL, PC-relative LDR, data-processing immediates.
fn arm_imm_mask(x: u32) -> u32 {
    if x & 0x0ff0_0000 == 0x0300_0000 || x & 0x0ff0_0000 == 0x0340_0000 {
        0x000f_0fff // movw/movt imm16
    } else if x & 0x0e00_0000 == 0x0a00_0000 {
        0x00ff_ffff // b/bl imm24
    } else if x & 0x0f7f_0000 == 0x051f_0000 || x & 0x0e00_0000 == 0x0200_0000 {
        // ldr literal imm12 / data-processing imm12 (rotate included)
        0x0000_0fff
    } else {
        0
    }
}

/// Thumb 32-bit instructions: (first halfword mask, second halfword mask).
fn thumb_mask32(a: u16, b: u16) -> (u16, u16) {
    if a & 0xfbf0 == 0xf240 || a & 0xfbf0 == 0xf2c0 {
        (0x040f, 0x700f) // MOVW/MOVT: i+imm4, imm3+imm8
    } else if a & 0xf800 == 0xf000 && b & 0xd000 == 0xd000 {
        (0x07ff, 0x2fff) // BL/BLX pair: S+imm10, J1+J2+imm11
    } else {
        (0, 0)
    }
}

fn thumb_mask16(x: u16) -> u16 {
    if x & 0xf800 == 0x4800 {
        0x00ff // LDR literal imm8
    } else {
        0
    }
}

/// The dump's type names, resolved through the metadata registration's types array and
/// the metadata's own tables (typedef names, generic parameter names).
struct Namer<'a> {
    g: &'a Game,
    td_names: Vec<String>,
    generics: Vec<String>,
}

impl<'a> Namer<'a> {
    fn ty(&self, idx: u64, depth: u8) -> String {
        match self.g.type_at(idx) {
            Some((data, bits)) => self.bits(data, bits, depth),
            None => format!("type#{idx}"),
        }
    }

    /// An Il2CppType struct the binary points at directly: { data, bits }, the type in
    /// bits 23:16, a class/enum definition or a payload in data.
    fn at(&self, tp: u64, depth: u8) -> String {
        let p = self.g.arch.ptr();
        let data = self.g.read(tp);
        let bits = self
            .g
            .off(tp)
            .map_or(0, |o| u(&self.g.so, o + p as usize, 4) as u32);
        self.bits(data, bits, depth)
    }

    fn bits(&self, data: u64, bits: u32, depth: u8) -> String {
        let p = self.g.arch.ptr();
        let ty = (bits >> 16) & 0xff;
        if depth > 3 {
            return "?".into();
        }
        match ty {
            0x01 => "void".into(),
            0x02 => "bool".into(),
            0x03 => "char".into(),
            0x04 => "sbyte".into(),
            0x05 => "byte".into(),
            0x06 => "short".into(),
            0x07 => "ushort".into(),
            0x08 => "int".into(),
            0x09 => "uint".into(),
            0x0a => "long".into(),
            0x0b => "ulong".into(),
            0x0c => "float".into(),
            0x0d => "double".into(),
            0x0e => "string".into(),
            0x16 => "TypedReference".into(),
            0x18 => "IntPtr".into(),
            0x19 => "UIntPtr".into(),
            0x1c => "object".into(),
            0x11 | 0x12 => self
                .td_names
                .get(data as usize)
                .cloned()
                .unwrap_or_else(|| format!("class#{data}")),
            0x0f => format!("{}*", self.at(data, depth + 1)),
            0x1d => format!("{}[]", self.at(data, depth + 1)),
            0x13 | 0x1e => self
                .generics
                .get(data as usize)
                .cloned()
                .unwrap_or_else(|| format!("T{data}")),
            0x15 => self.generic_inst(data, depth),
            0x14 => {
                // Il2CppArrayType: element type, lengths, lower bounds, then rank
                let rank = self.g.off(data + 3 * p).map_or(1, |o| u(&self.g.so, o, 1)) as usize;
                let elem = self.g.read(data);
                format!(
                    "{}[{}]",
                    self.at(elem, depth + 1),
                    ",".repeat(rank.saturating_sub(1))
                )
            }
            _ => format!("type#{ty:x}"),
        }
    }

    /// Il2CppGenericClass: a pointer to the definition Il2CppType, then the class
    /// instantiation (count + argument type pointers). "List`1" prints as List<int>.
    fn generic_inst(&self, gc: u64, depth: u8) -> String {
        let p = self.g.arch.ptr();
        let def = self.g.read(gc);
        let base = self.at(def, depth + 1);
        let base = base.rsplit('`').next().unwrap_or(&base).to_string();
        let inst = self.g.read(gc + p);
        if self.g.off(inst).is_none() {
            return format!("{base}<?>");
        }
        let (count, argv) = (self.g.read(inst), self.g.read(inst + p));
        let args: Vec<String> = (0..count.min(4))
            .map(|i| self.at(self.g.read(argv + i * p), depth + 1))
            .collect();
        let mut args = args;
        if count > 4 {
            args.push("...".into());
        }
        format!("{base}<{}>", args.join(","))
    }
}

/// The offset fallback, for binaries whose field-offset tables were not found (or whose
/// registration the signature scan missed): field order, primitive type sizes, alignment
/// and the inheritance chain, exactly what il2cpp's own layout pass would do. Generic
/// instantiations count as pointer-sized and explicit packing sizes (the typedef
/// bitfield's bits 7-10) are honored; value-type fields start at 0 while class fields
/// start after the 2-pointer object header. Marked `computed` in the dump: an estimate,
/// not ground truth.
/// One computed class layout: (instance size, alignment, per-field instance offsets —
/// None for statics and consts).
type ComputedLayout = (i64, i64, Vec<Option<i64>>);

fn computed_layout(
    g: &Game,
    meta: &Meta,
    t: u32,
    depth: u8,
    memo: &mut HashMap<u32, Option<ComputedLayout>>,
) -> Option<ComputedLayout> {
    if depth > 16 {
        return None;
    }
    if let Some(m) = memo.get(&t) {
        return m.clone();
    }
    memo.insert(t, None); // in-progress marker: breaks inheritance cycles
    let (md, sec, lay) = (&meta.md, &meta.sec, &meta.lay);
    let o = sec[TYPEDEFS].0 + t as usize * lay.typedef_rec;
    let bitfield = u(md, o + lay.td_bitfield, 4);
    let (valuetype, is_enum) = (bitfield & 1 == 1, bitfield & 2 != 0);
    let p = g.arch.ptr() as i64;
    let (fstart, fcount) = (
        u(md, o + lay.td_field_start, 4) as usize,
        u(md, o + lay.td_field_count, 2) as usize,
    );
    let fields: Vec<u64> = (0..fcount)
        .map(|i| {
            let fo = sec[FIELDS].0 + (fstart + i) * lay.field_rec;
            u(md, fo + lay.f_type, lay.type_w)
        })
        .collect();
    // explicit packing (bit 11 clear = specified): one of 0,1,2,4,8,16,32,64,128
    let pack_idx = (bitfield >> 6) & 0xf;
    let packing = if bitfield & (1 << 10) != 0 || pack_idx > 8 {
        None
    } else {
        let v = [0i64, 1, 2, 4, 8, 16, 32, 64, 128][pack_idx as usize];
        (v > 0).then_some(v)
    };
    let mut result = None;
    if is_enum {
        // an enum's fields are named constants: the size and alignment of the underlying type
        if let Some(e) = lay.td_element
            && let Some((_, bits)) = g.type_at(u(md, o + e, lay.type_w))
        {
            let (sz, al) = primitive_size(bits, p);
            result = Some((sz, al, vec![None; fcount]));
        }
    } else {
        // the inheritance chain: a class starts after the 2-pointer object header plus
        // its parent's instance fields; a value type starts at 0
        let mut cur = if valuetype { 0 } else { 2 * p };
        if !valuetype {
            let parent_ty = u(md, o + lay.td_parent, lay.type_w);
            if let Some((data, bits)) = g
                .type_at(parent_ty)
                .filter(|_| parent_ty != (1u64 << (8 * lay.type_w as u64)) - 1)
                && matches!((bits >> 16) & 0xff, 0x11 | 0x12)
                && let Some((ps, _pa, _)) = computed_layout(g, meta, data as u32, depth + 1, memo)
            {
                cur = ps;
            }
        }
        let mut max_align = if valuetype { 1 } else { p };
        let mut offs = Vec::with_capacity(fcount);
        for &ft in &fields {
            // statics and consts have no instance storage; the attrs come from the
            // field's Il2CppType (FIELD_ATTRIBUTE_STATIC 0x10, LITERAL 0x40)
            if let Some((_, bits)) = g.type_at(ft)
                && bits & 0xffff & (0x10 | 0x40) != 0
            {
                offs.push(None);
                continue;
            }
            let (sz, mut al) = match g.type_at(ft) {
                // a value-type field: its own layout, recursively (align included)
                Some((d, bits)) if (bits >> 16) & 0xff == 0x11 => {
                    computed_layout(g, meta, d as u32, depth + 1, memo)
                        .map_or((p, p), |(s, a, _)| (s, a))
                }
                Some((_, bits)) => primitive_size(bits, p),
                None => (p, p),
            };
            if let Some(pk) = packing {
                al = al.min(pk);
            }
            al = al.max(1);
            let off = (cur + al - 1) / al * al;
            offs.push(Some(off));
            cur = off + sz.max(1);
            max_align = max_align.max(al);
        }
        let size = (cur + max_align - 1) / max_align * max_align;
        result = Some((size, max_align, offs));
    }
    memo.insert(t, result.clone());
    result
}

/// (size, alignment) of the kinds an Il2CppType can hold; `p` is the pointer size for
/// the reference kinds (classes, strings, arrays, pointers, generics).
fn primitive_size(bits: u32, p: i64) -> (i64, i64) {
    match (bits >> 16) & 0xff {
        0x01 => (0, 1),               // void
        0x02 | 0x04 | 0x05 => (1, 1), // bool, sbyte, byte
        0x03 | 0x06 | 0x07 => (2, 2), // char (UTF-16), short, ushort
        0x08 | 0x09 | 0x0c => (4, 4), // int, uint, float
        0x0a | 0x0b | 0x0d => (8, 8), // long, ulong, double
        _ => (p, p),
    }
}

/// Does a field name look machine-renamed? The rename obfuscators emit one- to
/// two-letter names with optional digits ("a", "b7", "cc12", "Z9"). Legit short names
/// exist (x, y, hp, id), so the class-level verdict needs a majority — see
/// `obfuscation_reason`.
fn renamed_name(name: &str) -> bool {
    let b = name.as_bytes();
    if name.is_empty() || name.len() > 5 {
        return false;
    }
    let letters = |a: usize, e: usize| b[a..e].iter().all(|c| c.is_ascii_alphabetic());
    let digits = |a: usize, e: usize| b[a..e].iter().all(|c| c.is_ascii_digit());
    b.len() <= 2 && letters(0, b.len()) // a, b, xy, hp
        || (2..=5).contains(&b.len())
            && b[0].is_ascii_lowercase()
            && (1..=3).any(|l| letters(0, l) && (l == b.len() || digits(l, b.len()))) // a7, cc12, abc9
        || b.len() >= 2 && b[0].is_ascii_uppercase() && digits(1, b.len()) // Z9
}

/// Why a class's member names look machine-renamed: at least five fields and at least
/// 60% of them matching the short-name pattern. In a game whose classes were renamed,
/// the flagged ones are the game's own gameplay/logic — the framework classes keep
/// their names and their usual field shapes.
fn obfuscation_reason(name: &str, fields: &[FieldDef]) -> Option<String> {
    if fields.len() < 5 {
        return None;
    }
    let hits = fields.iter().filter(|f| renamed_name(&f.name)).count();
    let ratio = hits as f64 / fields.len() as f64;
    (hits >= 5 && ratio >= 0.6).then(|| {
        format!(
            "{hits} of {} member names match the machine-rename pattern (like 'a', 'b7', 'Z9'):              likely a game-logic class behind a renamer",
            fields.len()
        )
    })
    // a class named Game.Player with normal field names stays unflagged
    .map(|r| if name.len() > 2 && renamed_name(name.rsplit('.').next().unwrap_or(name)) {
        format!("{r}; the class name itself looks renamed too")
    } else {
        r
    })
}

/// Classes for the dump: field names, resolved types and offsets. The types table (the
/// registration's, or its own scan when the registration was not found) names types and
/// carries the field attrs; offsets come from the binary's field-offset tables when
/// readable, else they are computed from field order, type sizes, alignment and the
/// inheritance chain (marked `computed` — an estimate).
fn dump_classes(g: &Game, meta: &Meta) -> Vec<ClassDef> {
    let (md, sec, lay) = (&meta.md, &meta.sec, &meta.lay);
    let s = |i: u64| cstr(md, sec[STRINGS].0 + i as usize).to_string();
    let td_names: Vec<String> = (0..meta.td_count)
        .map(|t| {
            let o = sec[TYPEDEFS].0 + t * lay.typedef_rec;
            let (name, ns) = (s(u(md, o, 4)), s(u(md, o + 4, 4)));
            if ns.is_empty() {
                name
            } else {
                format!("{ns}.{name}")
            }
        })
        .collect();
    let generics: Vec<String> = (0..sec[GENERIC_PARAMS].1 / 16)
        .map(|i| s(u(md, sec[GENERIC_PARAMS].0 + i * 16 + 4, 4)))
        .collect();
    let namer = Namer {
        g,
        td_names,
        generics,
    };
    // image k owns typedefs [first, first+count)
    let images: Vec<(String, u64, u64)> = (0..meta.img_count)
        .map(|k| {
            let o = sec[lay.images].0 + k * lay.image_rec;
            (
                s(u(md, o, 4)),
                u(md, o + lay.i_first, lay.i_first_w),
                u(md, o + lay.i_count, lay.i_count_w),
            )
        })
        .collect();
    let have = g.types.is_some();
    let mut layouts: HashMap<u32, Option<ComputedLayout>> = HashMap::new();
    let mut out = Vec::new();
    'cls: for t in 0..meta.td_count as u64 {
        let o = sec[TYPEDEFS].0 + t as usize * lay.typedef_rec;
        let (name, ns) = (s(u(md, o, 4)), s(u(md, o + 4, 4)));
        // a class whose name reads empty survived a runtime patch or corruption badly:
        // skip it (counted in the dump's failures) instead of dumping noise
        if name.is_empty() || name == "?" {
            continue 'cls;
        }
        let bitfield = u(md, o + lay.td_bitfield, 4);
        let (fstart, fcount) = (
            u(md, o + lay.td_field_start, 4) as usize,
            u(md, o + lay.td_field_count, 2) as usize,
        );
        let class = if ns.is_empty() {
            name
        } else {
            format!("{ns}.{name}")
        };
        let offs: Vec<i32> = g
            .regs
            .as_ref()
            .and_then(|r| {
                let arr = g.read(r.field_offsets + t * g.arch.ptr());
                let n = g.off(arr)?;
                Some((0..fcount).map(|i| u(&g.so, n + i * 4, 4) as i32).collect())
            })
            .unwrap_or_default();
        let binary_offsets = offs.len() == fcount;
        // the binary sizes table, else the computed layout's size
        let size = g.regs.as_ref().and_then(|r| {
            let szp = g.read(r.sizes + t * g.arch.ptr());
            g.off(szp).map(|n| u(&g.so, n, 4) as i64)
        });
        let computed = (!binary_offsets || size.is_none())
            .then(|| computed_layout(g, meta, t as u32, 0, &mut layouts));
        let (size, size_computed) = match (size, computed.as_ref().and_then(|c| c.as_ref())) {
            (Some(s), _) => (Some(s), false),
            (None, Some((cs, _, _))) => (Some(*cs), true),
            (None, None) => (None, false),
        };
        let mut fields = Vec::new();
        for i in 0..fcount {
            let fo = sec[FIELDS].0 + (fstart + i) * lay.field_rec;
            let ftype = u(md, fo + lay.f_type, lay.type_w);
            let (attrs_static, attrs_const) = match g.type_at(ftype) {
                Some((_, bits)) => (bits & 0x10 != 0, bits & 0x40 != 0),
                None => (false, false),
            };
            // the offset: the binary table when readable (negative = static, no storage);
            // else the computed layout (statics/consts skipped there)
            let offset = if offs.get(i).is_some_and(|&v| v >= 0) {
                Some(offs[i] as i64)
            } else if let Some(Some((_, _, cofs))) = computed.as_ref().filter(|_| !binary_offsets)
                && let Some(off) = cofs.get(i).copied().flatten()
            {
                Some(off)
            } else {
                None
            };
            fields.push(FieldDef {
                name: s(u(md, fo + lay.f_name, 4)),
                type_name: if have {
                    namer.ty(ftype, 0)
                } else {
                    format!("type#{ftype}")
                },
                offset,
                token: u(md, fo + lay.f_token, 4) as u32,
                static_: attrs_static || offs.get(i).is_some_and(|&v| v < 0),
                const_: attrs_const,
            });
        }
        out.push(ClassDef {
            image: images
                .iter()
                .find(|(_, first, count)| (*first..*first + *count).contains(&t))
                .map_or_else(String::new, |(n, _, _)| n.clone()),
            name: class.clone(),
            index: t as u32,
            token: u(md, o + lay.td_token, 4) as u32,
            valuetype: bitfield & 1 == 1,
            enum_type: lay
                .td_element
                .filter(|_| have)
                .map(|e| u(md, o + e, lay.type_w))
                // all-ones (of the index width) marks a class with no enum underlying type
                .filter(|e| *e != (1u64 << (8 * lay.type_w as u64)) - 1)
                .map(|e| namer.ty(e, 1)),
            parent: have
                .then(|| namer.ty(u(md, o + lay.td_parent, lay.type_w), 2))
                .filter(|p| !p.starts_with("type#")),
            size,
            size_computed,
            offsets: if binary_offsets {
                "binary"
            } else if fields.iter().any(|f| f.offset.is_some()) {
                "computed"
            } else {
                ""
            },
            obfuscated: obfuscation_reason(class.as_str(), &fields),
            fields,
        });
    }
    out
}

/// ELF sections of the lib: arm64 or armv7 (ELF32). Anything without the ELF magic is a
/// flat memory dump: one section at base 0, so addresses are file offsets, and the
/// arch is tried both ways by the caller.
fn sections(d: &[u8]) -> Result<(Vec<Sec>, Option<Arch>, bool), String> {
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

/// Page an `adrp` instruction at `pc` points to.
fn adrp_page(pc: u64, x: u32) -> Option<u64> {
    if x & 0x9f00_0000 != 0x9000_0000 {
        return None;
    }
    let imm = ((((x >> 5) & 0x7ffff) << 2 | (x >> 29) & 3) as i64) << 43 >> 43;
    Some((pc & !0xfff).wrapping_add((imm << 12) as u64))
}

/// IL2CPP's lazily resolved metadata slots start as `(kind << 29) | (index << 1) | 1`; kind 5 is a string literal.
fn literal_index(v: u64) -> Option<usize> {
    (v < 1 << 32 && v & 1 == 1 && v >> 29 == 5).then_some(((v & 0x1fff_ffff) >> 1) as usize)
}

#[cfg(test)]
#[path = "../tests/apkscope/il2cpp.rs"]
mod tests;
