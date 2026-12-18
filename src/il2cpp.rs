//! Unity IL2CPP games: C# method names and addresses, string constants, and which method uses
//! which string, read from `global-metadata.dat` + `libil2cpp.so` without decompiling everything.
//! Metadata v24.0 through v31 (Unity 2017.1-2023.x, layouts verified against Il2CppDumper and
//! Unity's own runtime headers) and v38+ (Unity 6); the binary side reads arm64-v8a and
//! armeabi-v7a (ELF32), stripped or not, plus flat memory dumps of either.

mod aob;
mod cache;
mod dump;
mod elf;
mod game;
mod meta;
mod scan;
mod unprotect;

pub(crate) use aob::*;
pub(crate) use cache::*;
pub(crate) use dump::*;
pub(crate) use elf::*;
pub(crate) use game::*;
pub(crate) use meta::*;
pub(crate) use unprotect::*;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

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
pub(crate) struct Sec {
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

/// Raw pair input: a `libil2cpp.so` (or a memory dump of one) plus a `global-metadata.dat`.
/// One memory-dump fragment: the address it was captured at and its bytes.
pub struct Segment {
    pub base: u64,
    pub data: Vec<u8>,
}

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
pub(crate) struct Layout {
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

/// The parsed metadata: sections, layout, literals, and the string tables' state.
pub(crate) struct Meta {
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

/// Page an `adrp` instruction at `pc` points to.
pub(crate) fn adrp_page(pc: u64, x: u32) -> Option<u64> {
    if x & 0x9f00_0000 != 0x9000_0000 {
        return None;
    }
    let imm = ((((x >> 5) & 0x7ffff) << 2 | (x >> 29) & 3) as i64) << 43 >> 43;
    Some((pc & !0xfff).wrapping_add((imm << 12) as u64))
}

/// IL2CPP's lazily resolved metadata slots start as `(kind << 29) | (index << 1) | 1`; kind 5 is a string literal.
pub(crate) fn literal_index(v: u64) -> Option<usize> {
    (v < 1 << 32 && v & 1 == 1 && v >> 29 == 5).then_some(((v & 0x1fff_ffff) >> 1) as usize)
}

#[cfg(test)]
#[path = "../tests/apkscope/il2cpp.rs"]
mod tests;
