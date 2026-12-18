//! Loading a game and the analysis pass that fills a `Game`: metadata parse,
//! registration scan, method table, relocations, types table.

use super::*;
use std::collections::{HashMap, HashSet};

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
    pub(crate) fn type_at(&self, idx: u64) -> Option<(u64, u32)> {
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
}
