//! The dump itself: class and field names, type resolution, computed offsets,
//! obfuscation flags, and the versioned JSON document.

use super::*;
use std::collections::HashMap;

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
pub(crate) fn renamed_name(name: &str) -> bool {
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
pub(crate) fn obfuscation_reason(name: &str, fields: &[FieldDef]) -> Option<String> {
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
pub(crate) fn dump_classes(g: &Game, meta: &Meta) -> Vec<ClassDef> {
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

impl Game {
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
}
