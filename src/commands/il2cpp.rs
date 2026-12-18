//! Unity (il2cpp) command: methods, strings, calls, a dump.cs-style class dump,
//! field search, the literal table and AOB signatures.

use crate::cli::{self, Il2cppArgs};
use crate::session;
use serde_json::json;

pub fn il2cpp(a: &Il2cppArgs) -> Result<(), String> {
    if !a.diff.is_empty() {
        return diff(a);
    }
    // the field/type search reads the same class dump
    let dump = a.dump || a.field.is_some() || a.type_.is_some();
    if (a.so.is_some() || a.metadata.is_some()) && a.inputs.is_empty() {
        let (so, md) = (a.so.as_deref(), a.metadata.as_deref());
        return match (so, md) {
            (Some(s), Some(m)) => {
                // --so takes a file, a directory of START-LENGTH.bin fragments or a
                // .json manifest — the latter two are merged into one image (addresses
                // become offsets from the lowest captured base)
                let is_dir = std::fs::metadata(s)
                    .map(|m| m.is_dir())
                    .unwrap_or(false);
                let segs = if is_dir || s.ends_with(".json") {
                    let (base_low, segs) = crate::il2cpp::load_segments(s)?;
                    let img = crate::il2cpp::merge_segments(base_low, &segs)?;
                    crate::note!(
                        "merged {} fragment(s) from {:#x}: addresses are offsets from the lowest base",
                        segs.len(),
                        base_low
                    );
                    Some((base_low, segs, img))
                } else {
                    None
                };
                let meta = std::fs::read(m).map_err(|e| format!("{m}: {e}"))?;
                // the parsed-dump cache covers the raw pair too (keyed by both contents)
                let so_bytes = |plain: &str| std::fs::read(plain).ok();
                let cached = if dump && !a.no_cache {
                    let key = match &segs {
                        Some((_, _, img)) => Some(img.clone()),
                        None => so_bytes(s),
                    };
                    key.and_then(|k| crate::il2cpp::cache_read(&meta, &k, None))
                } else {
                    None
                };
                if let Some(g) = cached {
                    crate::note!("served from the parsed-dump cache (--no-cache re-parses)");
                    return run(a, g);
                }
                let g = match segs {
                    Some((base_low, ref segs, ref img)) => {
                        let g = crate::il2cpp::Game::new(&meta, img.clone(), None, dump)?;
                        if let Some(out) = &a.rebuild_so {
                            crate::il2cpp::rebuild_elf(g.arch, base_low, segs, out)?;
                            crate::note!("wrote {out}: a loadable ELF, one PT_LOAD per fragment");
                        }
                        g
                    }
                    None => {
                        let so = std::fs::read(s).map_err(|e| format!("{s}: {e}"))?;
                        let g = crate::il2cpp::Game::new(&meta, so, None, dump)?;
                        if let Some(out) = &a.rebuild_so {
                            let segs = vec![crate::il2cpp::Segment {
                                base: 0,
                                data: std::fs::read(s).unwrap_or_default(),
                            }];
                            crate::il2cpp::rebuild_elf(g.arch, 0, &segs, out)?;
                            crate::note!("wrote {out}: the flat dump wrapped as a loadable ELF");
                        }
                        g
                    }
                };
                if dump && !a.no_cache && !g.cached {
                    let key = match &segs {
                        Some((_, _, img)) => Some(img.clone()),
                        None => so_bytes(s),
                    };
                    if let Some(k) = key {
                        crate::il2cpp::cache_write(&g, &meta, &k, None);
                    }
                }
                run(a, g)
            }
            (Some(_), None) => Err("--so also needs --metadata (the raw file-pair input)".into()),
            _ => Err("--metadata also needs --so (the raw file-pair input)".into()),
        };
    }
    if !a.inputs.is_empty() && a.rebuild_so.is_some() {
        return Err("--rebuild-so needs --so (the raw or dumped lib)".into());
    }
    if a.inputs.is_empty() {
        return Err(
            "usage: apkscope il2cpp <apk|xapk>... [--uses TEXT] [--method NAME] [--dump] \
             [--field NAME] [--literals] [--aob [LEN]] [--abi NAME] \
             or: apkscope il2cpp --so libil2cpp.so --metadata global-metadata.dat"
                .into(),
        );
    }
    run(a, crate::il2cpp::load(&a.inputs, a.abi.as_deref(), dump)?)
}

fn run(a: &Il2cppArgs, g: crate::il2cpp::Game) -> Result<(), String> {
    if a.dump {
        return dump(&g);
    }
    if a.field.is_some() || a.type_.is_some() {
        return search(&g, a.field.as_deref(), a.type_.as_deref());
    }
    if a.literals {
        return emit(
            g.literals
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    (
                        format!("#{i}  {}", session::json_str(s)),
                        json!({"index": i, "value": s}),
                    )
                })
                .collect(),
        );
    }
    if let Some(len) = a.aob {
        return aob(&g, len, a.aob_filter.as_deref(), &a.aob_format);
    }
    let name = |addr: u64| match g.method_at(addr) {
        Some((m, 0)) => format!(
            "0x{:x}  {}  {}{}{}",
            m.addr,
            m.image,
            m.name,
            if m.thumb { "  [thumb]" } else { "" },
            if g.method_empty(m) { "  [empty]" } else { "" }
        ),
        Some((m, n)) => format!(
            "0x{:x}  {}  {}{}{}  (+{n} share this code)",
            m.addr,
            m.image,
            m.name,
            if m.thumb { "  [thumb]" } else { "" },
            if g.method_empty(m) { "  [empty]" } else { "" }
        ),
        None => format!("0x{addr:x}  ?"),
    };
    if let Some(text) = &a.uses {
        let mut hits: std::collections::BTreeMap<usize, std::collections::BTreeSet<u64>> =
            Default::default();
        for (pc, k) in g.literal_uses() {
            if g.literals[k].contains(text) {
                hits.entry(k)
                    .or_default()
                    .insert(g.method_at(pc).map_or(pc, |(m, _)| m.addr));
            }
        }
        let mut rows = Vec::new();
        for (k, at) in hits {
            rows.push((
                session::json_str(&g.literals[k]),
                json!({"index": k, "value": g.literals[k]}),
            ));
            for a in at {
                let line = name(a);
                rows.push((line.clone(), json!({"method": line})));
            }
        }
        return emit(rows);
    }
    if let Some(f) = &a.method {
        let mut rows = Vec::new();
        for m in g.methods.iter().filter(|m| m.name.contains(f)) {
            let head = format!(
                "{}  {}  0x{:x}{}{}",
                m.image,
                m.name,
                m.addr,
                if m.thumb { "  [thumb]" } else { "" },
                if g.method_empty(m) { "  [empty]" } else { "" }
            );
            let (lits, calls) = g.scan(m.addr, g.end_of(m.addr), m.thumb);
            rows.push((
                head.clone(),
                json!({"image": m.image, "method": m.name, "addr": format!("0x{:x}", m.addr), "thumb": m.thumb, "empty": g.method_empty(m)}),
            ));
            for (pc, k) in lits {
                let line = format!("  0x{pc:x}  string  {}", session::json_str(&g.literals[k]));
                rows.push((
                    line.clone(),
                    json!({"addr": format!("0x{pc:x}"), "string": g.literals[k]}),
                ));
            }
            // direct calls to known method starts; shared bodies show one of the names
            for (pc, t) in calls {
                if g.method_at(t).is_some_and(|(c, _)| c.addr == t) {
                    let line = format!("  0x{pc:x}  call    {}", name(t));
                    rows.push((
                        line.clone(),
                        json!({"addr": format!("0x{pc:x}"), "call": name(t)}),
                    ));
                }
            }
        }
        return emit(rows);
    }
    // default: every method with its address
    emit(
        g.methods
            .iter()
            .map(|m| {
                // methods that share this body (identical code folding)
                let shared = g.methods.iter().filter(|x| x.addr == m.addr).count() - 1;
                (
                    format!(
                        "0x{:x}  {}  {}{}{}{}",
                        m.addr,
                        m.image,
                        m.name,
                        if m.thumb { "  [thumb]" } else { "" },
                        if g.method_empty(m) { "  [empty]" } else { "" },
                        if shared > 0 {
                            format!("  (+{shared} share this code)")
                        } else {
                            String::new()
                        },
                    ),
                    json!({
                        "addr": format!("0x{:x}", m.addr),
                        "image": m.image,
                        "method": m.name,
                        "thumb": m.thumb,
                        "empty": g.method_empty(m),
                        "shared_bodies": shared,
                    }),
                )
            })
            .collect(),
    )
}

/// Lines + JSON rows in one: `--json` turns the rows into an array, text prints the lines
/// (both respect `--offset/--limit`).
fn emit(rows: Vec<(String, serde_json::Value)>) -> Result<(), String> {
    if cli::out_opts().json {
        let o = cli::out_opts();
        let page: Vec<serde_json::Value> = rows
            .iter()
            .skip(o.offset)
            .take(o.limit)
            .map(|(_, v)| v.clone())
            .collect();
        if page.len() < rows.len() {
            crate::note!("{} of {} shown (--offset/--limit)", page.len(), rows.len());
        }
        return cli::emit(&format!("{}\n", serde_json::Value::Array(page)));
    }
    cli::emit_list(&rows.into_iter().map(|(l, _)| l).collect::<Vec<_>>())
}

/// The dump.cs-style class dump: text by default, one machine-readable JSON document
/// with `--json`.
fn dump(g: &crate::il2cpp::Game) -> Result<(), String> {
    let (unity, est) = g.unity.clone().unwrap_or(("?".into(), false));
    if cli::out_opts().json {
        let doc = json!({
            "metadata_version": g.meta_ver,
            "metadata_version_detail": g.meta_detail,
            "unity": unity,
            "unity_estimated": est,
            "arch": g.arch.name(),
            "abi": g.abi,
            "flat_dump": g.flat,
            "protected": g.protected,
            "failures": g.failures,
            "salvage": g.salvage,
            "sections": g.sections.iter().map(|x| json!({
                "name": x.name,
                "offset": x.offset,
                "size": x.size,
                "count": x.count,
                "state": if x.clamped { "clamped" } else { "ok" },
            })).collect::<Vec<_>>(),
            "thumb_note": "arm32 method addresses have the Thumb bit cleared (arm64: null)",
            "registrations": {
                "metadata": g.regs.as_ref().map(|r| format!("0x{:x}", r.addr)),
                "code_gen_modules": g
                    .regs
                    .as_ref()
                    .filter(|r| r.code_gen_modules != 0)
                    .map(|r| format!("0x{:x}", r.code_gen_modules)),
                "types": g.types_table().map(|a| format!("0x{:x}", a)),
            },
            "classes": g.classes.iter().map(|c| {
                json!({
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
                    "fields": c.fields.iter().map(|f| json!({
                        "name": f.name,
                        "type": f.type_name,
                        "offset": f.offset,
                        "token": f.token,
                        "static": f.static_,
                        "const": f.const_,
                    })).collect::<Vec<_>>(),
                })
            }).collect::<Vec<_>>(),
        });
        return cli::emit(&format!("{doc}\n"));
    }
    let mut out = vec![format!(
        "// metadata v{}, unity {unity}{} ({}{}), {}",
        g.meta_detail,
        if est {
            " (estimated from the metadata version)"
        } else {
            " (from libil2cpp.so)"
        },
        g.arch.name(),
        g.abi
            .as_deref()
            .map(|a| format!(", {a}"))
            .unwrap_or_default(),
        if g.flat {
            "dumped image (addresses are file offsets)"
        } else {
            "libil2cpp.so"
        },
    )];
    if let Some(p) = &g.protected {
        out.push(format!("// protected: {p}"));
    }
    for f in &g.failures {
        out.push(format!("// limit: {f}"));
    }
    for s in &g.salvage {
        out.push(format!("// salvage: {s}"));
    }
    if let Some(r) = &g.regs {
        out.push(format!(
            "// metadata registration at 0x{:x}{}",
            r.addr,
            if r.code_gen_modules != 0 {
                format!(", code-gen module array at 0x{:x}", r.code_gen_modules)
            } else {
                String::new()
            }
        ));
    }
    if g.arch == crate::il2cpp::Arch::Arm32 {
        out.push("// arm32: method addresses have the Thumb bit cleared (dump.cs-style)".into());
    }
    let mut any_computed = false;
    for c in &g.classes {
        any_computed |= c.offsets == "computed" || c.size_computed;
    }
    if any_computed {
        out.push("// some offsets/sizes are computed (field order, type sizes, alignment, inheritance) — the binary's tables were not found".into());
    }
    for c in &g.classes {
        out.push(format!("// Image: {}", c.image));
        let kind = if c.enum_type.is_some() {
            "enum"
        } else if c.valuetype {
            "struct"
        } else {
            "class"
        };
        let base = c
            .parent
            .clone()
            .map(|p| format!(" : {p}"))
            .unwrap_or_default();
        let size = c
            .size
            .map(|s| {
                format!(
                    " // size {s:#x}{}",
                    if c.size_computed { " (computed)" } else { "" }
                )
            })
            .unwrap_or_default();
        out.push(format!(
            "public {kind} {}{base}  // TypeDefIndex: {}{size}{}",
            c.name,
            c.index,
            if c.offsets == "computed" {
                " (offsets computed)"
            } else {
                ""
            }
        ));
        out.push("{".into());
        if !c.fields.is_empty() {
            out.push("    // Fields".into());
            for f in &c.fields {
                let off = if f.const_ {
                    " // const".to_string()
                } else if f.static_ {
                    match f.offset {
                        Some(o) if o >= 0 => format!(" // static {o:#x}"),
                        _ => " // static".to_string(),
                    }
                } else {
                    match f.offset {
                        Some(o) => format!(" // {o:#x}"),
                        None => " // offset unknown".to_string(),
                    }
                };
                let mods = if f.const_ {
                    "const "
                } else if f.static_ {
                    "static "
                } else {
                    ""
                };
                out.push(format!("    public {mods}{} {};{off}", f.type_name, f.name));
            }
        }
        out.push("}".into());
    }
    cli::emit_list(&out)
}

/// Find classes and fields by name (and fields by type name): what a cheat-engine
/// workflow needs — class, offset, type.
fn search(g: &crate::il2cpp::Game, field: Option<&str>, type_: Option<&str>) -> Result<(), String> {
    let mut rows = Vec::new();
    for c in &g.classes {
        if let Some(f) = field
            && c.name.to_lowercase().contains(&f.to_lowercase())
        {
            rows.push((
                format!("{}  {}  class  ({} fields)", c.image, c.name, c.fields.len()),
                json!({"image": c.image, "class": c.name, "kind": "class", "fields": c.fields.len()}),
            ));
        }
        for fl in &c.fields {
            let hit_name =
                field.is_some_and(|f| fl.name.to_lowercase().contains(&f.to_lowercase()));
            let hit_type =
                type_.is_some_and(|t| fl.type_name.to_lowercase().contains(&t.to_lowercase()));
            if !hit_name && !hit_type {
                continue;
            }
            let off = match fl.offset {
                Some(o) if o < 0 => "static".to_string(),
                Some(o) => format!("{o:#x}"),
                None => "?".to_string(),
            };
            rows.push((
                format!(
                    "{}  {}  {}  {off}  {}",
                    c.image, c.name, fl.name, fl.type_name
                ),
                json!({
                    "image": c.image, "class": c.name, "kind": "field",
                    "field": fl.name, "type": fl.type_name, "offset": fl.offset, "token": fl.token,
                }),
            ));
        }
    }
    emit(rows)
}

/// The --aob export: masked scan signatures per method, filterable by class / method /
/// namespace text, deduplicated (methods sharing one code body share a signature) and
/// marked `[thumb]` / `[empty]`. `format` picks text (the default), json, csv, a C header
/// table (bytes + mask pairs) or a C# table.
fn aob(
    g: &crate::il2cpp::Game,
    len: usize,
    filter: Option<&str>,
    format: &str,
) -> Result<(), String> {
    let sigs = g.aob_sigs(len, filter);
    match format {
        "text" => emit(
            sigs.iter()
                .map(|r| {
                    (
                        g.aob_line(r),
                        json!({
                            "addr": format!("0x{:x}", r.addr),
                            "image": r.image,
                            "method": r.methods[0],
                            "methods": r.methods,
                            "thumb": r.thumb,
                            "empty": r.empty,
                            "aob": r.pattern,
                        }),
                    )
                })
                .collect(),
        ),
        "json" => {
            let doc = json!(sigs
                .iter()
                .map(|r| json!({
                    "addr": format!("0x{:x}", r.addr),
                    "image": r.image,
                    "methods": r.methods,
                    "thumb": r.thumb,
                    "empty": r.empty,
                    "aob": r.pattern,
                }))
                .collect::<Vec<_>>());
            cli::emit(&format!("{doc}\n"))
        }
        "csv" => cli::emit(&g.aob_csv(&sigs)),
        "cpp" => cli::emit(&g.aob_cpp(&sigs)),
        "cs" => cli::emit(&g.aob_cs(&sigs)),
        f => Err(format!(
            "unknown --aob-format {f:?}: text, json, csv, cpp or cs"
        )),
    }
}

/// `--diff OLD NEW`: what changed between two game versions. OLD and NEW are `--dump
/// --json` outputs (or APKs / xapks, dumped on the fly): classes and fields that
/// appeared, disappeared, changed type, and — the cheat-update question — offsets,
/// sizes and method addresses that moved.
fn diff(a: &Il2cppArgs) -> Result<(), String> {
    let load_dump = |p: &str| -> Result<serde_json::Value, String> {
        let bytes = std::fs::read(p).map_err(|e| format!("{p}: {e}"))?;
        if bytes.first() == Some(&b'{') {
            serde_json::from_slice(&bytes).map_err(|e| format!("{p}: {e}"))
        } else if bytes.get(..2) == Some(b"PK") {
            // an APK / XAPK: run the dump pipeline (through the cache)
            let g = crate::il2cpp::load(&[p.to_string()], a.abi.as_deref(), true)?;
            Ok(g.dump_doc())
        } else {
            Err(format!("{p}: neither a --dump --json output nor an APK"))
        }
    };
    let (old, new) = (load_dump(&a.diff[0])?, load_dump(&a.diff[1])?);
    let (lines, doc) = diff_docs(&old, &new);
    if cli::out_opts().json {
        return cli::emit(&format!("{doc}\n"));
    }
    cli::emit_list(&lines)
}

/// The diff of two dump documents: text lines (## sections, +/-/~ entries) and the same
/// as a machine-readable JSON object.
fn diff_docs(old: &serde_json::Value, new: &serde_json::Value) -> (Vec<String>, serde_json::Value) {
    fn classes(v: &serde_json::Value) -> std::collections::BTreeMap<String, &serde_json::Value> {
        v["classes"]
            .as_array()
            .map(|a| a.iter().map(|c| (c["name"].as_str().unwrap_or("").to_string(), c)).collect())
            .unwrap_or_default()
    }
    let methods = |v: &serde_json::Value| -> std::collections::BTreeMap<String, String> {
        v["methods"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|m| {
                        let n = m["method"].as_str()?;
                        let addr = m["addr"].as_str()?;
                        Some((n.to_string(), addr.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let (oc, nc) = (classes(old), classes(new));
    let mut lines = Vec::new();
    let mut doc = json!({"schema": {"name": "apkscope.il2cpp.diff", "version": 1}});
    // classes added / removed
    let (added, gone): (Vec<&String>, Vec<&String>) = (
        nc.keys().filter(|k| !oc.contains_key(*k)).collect(),
        oc.keys().filter(|k| !nc.contains_key(*k)).collect(),
    );
    lines.push(format!("## classes: +{} -{}", added.len(), gone.len()));
    lines.extend(added.iter().map(|k| format!("+ {k}")));
    lines.extend(gone.iter().map(|k| format!("- {k}")));
    doc["classes"] = json!({
        "added": added, "removed": gone,
    });
    // fields of the classes both versions have: added, removed, retyped
    let mut f_added = Vec::new();
    let mut f_gone = Vec::new();
    let mut f_typed = Vec::new();
    let mut moved = Vec::new();
    for (name, c) in oc.iter().filter(|(k, _)| nc.contains_key(*k)) {
        let fields = |v: &serde_json::Value| -> std::collections::BTreeMap<String, (String, serde_json::Value)> {
            v["fields"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|f| {
                            Some((
                                f["name"].as_str()?.to_string(),
                                (f["type"].as_str()?.to_string(), f["offset"].clone()),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let new_c = &nc[name.as_str()];
        let (of_, nf) = (fields(c), fields(new_c));
        f_added.extend(nf.iter().filter(|(k, _)| !of_.contains_key(*k)).map(|(k, _)| format!("{name}#{k}")));
        f_gone.extend(of_.iter().filter(|(k, _)| !nf.contains_key(*k)).map(|(k, _)| format!("{name}#{k}")));
        for (k, (ty, off)) in nf.iter() {
            if let Some((oty, ooff)) = of_.get(k) {
                if ty != oty {
                    f_typed.push(format!("~ {name}#{k}: {oty} -> {ty}"));
                }
                if off != ooff {
                    moved.push(format!(
                        "~ {name}#{k}: offset {} -> {}",
                        ooff.as_i64().map(|v| format!("{v:#x}")).unwrap_or_else(|| ooff.to_string()),
                        off.as_i64().map(|v| format!("{v:#x}")).unwrap_or_else(|| off.to_string())
                    ));
                }
            }
        }
    }
    lines.push(format!("## fields: +{} -{}", f_added.len(), f_gone.len()));
    lines.extend(f_added.iter().map(|f| format!("+ {f}")));
    lines.extend(f_gone.iter().map(|f| format!("- {f}")));
    lines.extend(f_typed.iter().cloned());
    doc["fields"] = json!({
        "added": f_added, "removed": f_gone, "retyped": f_typed,
    });
    lines.push(format!("## offsets moved: {}", moved.len()));
    lines.extend(moved.iter().cloned());
    doc["moved_offsets"] = json!(moved);
    // instance sizes that changed
    let mut sizes = Vec::new();
    for (name, c) in oc.iter().filter(|(k, _)| nc.contains_key(*k)) {
        if c["size"] != nc[name.as_str()]["size"] {
            sizes.push(format!(
                "~ {name}: size {} -> {}",
                c["size"], nc[name.as_str()]["size"]
            ));
        }
    }
    if !sizes.is_empty() {
        lines.push(format!("## sizes: {}", sizes.len()));
        lines.extend(sizes.iter().cloned());
    }
    doc["sizes"] = json!(sizes);
    // methods of both: added, removed, relocated
    let (om, nm) = (methods(old), methods(new));
    let (m_added, m_gone): (Vec<&String>, Vec<&String>) = (
        nm.keys().filter(|k| !om.contains_key(*k)).collect(),
        om.keys().filter(|k| !nm.contains_key(*k)).collect(),
    );
    lines.push(format!("## methods: +{} -{}", m_added.len(), m_gone.len()));
    lines.extend(m_added.iter().map(|k| format!("+ {k}")));
    lines.extend(m_gone.iter().map(|k| format!("- {k}")));
    let mut relocated = Vec::new();
    for (k, addr) in nm.iter() {
        if let Some(o) = om.get(k).filter(|o| *o != addr) {
            relocated.push(format!("~ {k}: {o} -> {addr}"));
        }
    }
    lines.push(format!("## method addresses moved: {}", relocated.len()));
    lines.extend(relocated.iter().cloned());
    doc["methods"] = json!({
        "added": m_added, "removed": m_gone, "relocated": relocated,
    });
    (lines, doc)
}

#[cfg(test)]
#[path = "../../tests/apkscope/commands_il2cpp.rs"]
mod tests;
