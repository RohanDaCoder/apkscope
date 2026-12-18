use super::*;

#[test]
fn adrp() {
    // adrp x0 at 0x12719f0 in a real game, +0x1c5a pages
    assert_eq!(adrp_page(0x12719f0, 0xd000e2c0), Some(0x2ecb000));
    assert_eq!(adrp_page(0x1000, 0x91182000), None); // add, not adrp
}

#[test]
fn literal_slots() {
    assert_eq!(literal_index(0xa000_8233), Some(16665));
    assert_eq!(literal_index(0x8000_0003), None); // kind 4: a method, not a string
    assert_eq!(literal_index(0x2d72c90), None); // a plain pointer
}

#[test]
fn unity_version_strings() {
    assert_eq!(parse_unity_version("2022.3.16f1"), Some("2022.3.16f1"));
    assert_eq!(parse_unity_version("6000.0.23f1"), Some("6000.0.23f1"));
    assert_eq!(parse_unity_version("5.6.1p4"), Some("5.6.1p4"));
    assert_eq!(parse_unity_version("6000.1.0b3"), Some("6000.1.0b3"));
    assert_eq!(parse_unity_version("1.2.3"), None); // not a Unity major
    assert_eq!(parse_unity_version("10.20.30f1"), None);
    assert_eq!(parse_unity_version("2022.f1"), None); // no minor
    assert_eq!(parse_unity_version("not a version"), None);
    assert_eq!(parse_unity_version(""), None);
}

#[test]
fn unity_version_fallback() {
    // verified against Il2CppInspector's table, Il2CppDumper's support commits and the
    // METADATA_VERSION constants of Unity's own runtime headers
    assert_eq!(unity_from_meta(24, 0), Some("2017.1-2018.2"));
    assert_eq!(unity_from_meta(24, 1), Some("2018.3-2019.1"));
    assert_eq!(unity_from_meta(24, 2), Some("2019.1-2019.3"));
    assert_eq!(unity_from_meta(24, 4), Some("2019.4-2020.1"));
    assert_eq!(unity_from_meta(27, 0), Some("2020.2-2021.1"));
    assert_eq!(unity_from_meta(29, 0), Some("2021.2-2023.x"));
    assert_eq!(unity_from_meta(31, 0), Some("2022.3.34+ / 2023.x / 6000.0"));
    assert!(unity_from_meta(38, 0).unwrap().contains("Unity 6"));
    assert_eq!(unity_from_meta(30, 0), None);
}

#[test]
fn elf32_arm_sections() {
    // a tiny ELF32 arm file: code (exec), rodata (read-only alloc), data (writable alloc)
    let mut d = vec![0u8; 0x160];
    d[..4].copy_from_slice(b"\x7fELF");
    d[4] = 1; // ELFCLASS32
    d[18..20].copy_from_slice(&0x28u16.to_le_bytes()); // EM_ARM
    let (shoff, ent, n) = (0x60usize, 40usize, 3);
    d[0x20..0x24].copy_from_slice(&(shoff as u32).to_le_bytes());
    d[0x2e..0x30].copy_from_slice(&(ent as u16).to_le_bytes());
    d[0x30..0x32].copy_from_slice(&(n as u16).to_le_bytes());
    let mut sec = |i: usize, ty: u32, flags: u32, addr: u32, off: u32, size: u32| {
        let o = shoff + i * ent;
        d[o + 4..o + 8].copy_from_slice(&ty.to_le_bytes());
        d[o + 8..o + 12].copy_from_slice(&flags.to_le_bytes());
        d[o + 0xc..o + 0x10].copy_from_slice(&addr.to_le_bytes());
        d[o + 0x10..o + 0x14].copy_from_slice(&off.to_le_bytes());
        d[o + 0x14..o + 0x18].copy_from_slice(&size.to_le_bytes());
    };
    sec(0, 1, 0x6, 0x1000, 0x100, 0x10); // .text: alloc + exec
    sec(1, 1, 0x2, 0x2000, 0x110, 0x20); // .rodata: alloc
    sec(2, 1, 0x3, 0x3000, 0x130, 0x30); // .data: alloc + write
    let (secs, arch, flat) = sections(&d).unwrap();
    assert_eq!(arch, Some(Arch::Arm32));
    assert!(!flat);
    assert_eq!(secs.len(), 3);
    assert_eq!(
        (secs[0].addr, secs[0].off, secs[0].size, secs[0].flags),
        (0x1000, 0x100, 0x10, 6)
    );
    assert_eq!(
        (secs[2].addr, secs[2].off, secs[2].size, secs[2].ty),
        (0x3000, 0x130, 0x30, 1)
    );
}

#[test]
fn not_an_elf_is_a_flat_dump() {
    let d = vec![7u8; 64];
    let (secs, arch, flat) = sections(&d).unwrap();
    assert_eq!(arch, None);
    assert!(flat);
    assert_eq!(
        (secs[0].addr, secs[0].off, secs[0].size as usize),
        (0, 0, 64)
    );
}

#[test]
fn wrong_machine_rejected() {
    let mut d = vec![0u8; 64];
    d[..4].copy_from_slice(b"\x7fELF");
    d[4] = 2;
    d[18..20].copy_from_slice(&0x3e00u16.to_le_bytes()); // x86-64
    assert!(sections(&d).unwrap_err().contains("not arm64"));
}

// ---------------- the synthetic v31 / v38 game ----------------
// A minimal but complete metadata file + a dumped arm32 libil2cpp image, laid out the
// way the real files are (record layouts verified against LibCpp2IL / Il2CppDumper).

/// Metadata with 2 classes (Game.Player : UnityEngine.MonoBehaviour, fields int health
/// and int[] position, one method get_health), 1 image, 2 literals.
/// v31 builds 8-byte (offset, size) header pairs; v38 12-byte (offset, size, count)
/// triples and u32 literal offsets (table indices all 4 bytes: t = g = td = 4).
fn build_metadata(ver: u32) -> Vec<u8> {
    let v38 = ver >= 38;
    let stride = if v38 { 12 } else { 8 };
    let mut strings = Vec::new();
    let sid = |s: &str, strings: &mut Vec<u8>| {
        let at = strings.len() as u64;
        strings.extend_from_slice(s.as_bytes());
        strings.push(0);
        at
    };
    let (s_dll, s_mono_ns) = (
        sid("Assembly-CSharp.dll", &mut strings),
        sid("UnityEngine", &mut strings),
    );
    let (s_ns, s_player) = (sid("Game", &mut strings), sid("Player", &mut strings));
    let (s_health, s_position) = (sid("health", &mut strings), sid("position", &mut strings));
    let (s_get, s_mono) = (
        sid("get_health", &mut strings),
        sid("MonoBehaviour", &mut strings),
    );

    let literals = ["hello il2cpp", "world"];
    let mut lits_data = Vec::new();
    // v31: {length, dataIndex} records; v38: a plain array of start offsets
    let mut lits_v31 = Vec::new();
    let mut lits_v38: Vec<u32> = Vec::new();
    for l in literals {
        lits_v38.push(lits_data.len() as u32);
        lits_v31.extend_from_slice(&(l.len() as u32).to_le_bytes());
        lits_v31.extend_from_slice(&(lits_data.len() as u32).to_le_bytes());
        lits_data.extend_from_slice(l.as_bytes());
    }
    let lit_recs: Vec<u8> = if v38 {
        lits_v38.iter().flat_map(|o| o.to_le_bytes()).collect()
    } else {
        lits_v31
    };

    // fields: name, typeIndex (into the binary types array), token
    let mut fields = Vec::new();
    for (name, ty, tok) in [
        (s_health, 2u32, 0x0400_0001u32),
        (s_position, 3, 0x0400_0002),
    ] {
        fields.extend_from_slice(&(name as u32).to_le_bytes());
        fields.extend_from_slice(&ty.to_le_bytes());
        fields.extend_from_slice(&tok.to_le_bytes());
    }

    // methods (36 bytes for both v31 and v38-with-4-byte-indices): name, declaringType,
    // returnType, returnParameterToken(v31), parameterStart, genericContainer, token,
    // flags, iflags, slot, parameterCount
    let mut methods = Vec::new();
    for w in [s_get as u32, 0, 2, 0, 0xffff_ffff, 0xffff_ffff, 0x0600_0001] {
        methods.extend_from_slice(&w.to_le_bytes());
    }
    methods.extend_from_slice(&[0u8; 8]);

    // typedefs: v31 = 88 bytes (element type index at +20); v38 = 84 bytes (no element,
    // base = 8+3t+g = 24: fieldStart +28, methodStart +32, method_count +60,
    // field_count +64, bitfield +76, token +80)
    let td = |name: u64,
              ns: u64,
              parent: i32,
              field_start: u32,
              field_count: u32,
              method_start: u32,
              method_count: u32,
              token: u32,
              tds: &mut Vec<u8>| {
        let mut r = vec![0xffu8; if v38 { 84 } else { 88 }];
        r[0..4].copy_from_slice(&(name as u32).to_le_bytes());
        r[4..8].copy_from_slice(&(ns as u32).to_le_bytes());
        r[8..12].copy_from_slice(&0i32.to_le_bytes()); // byval
        r[12..16].copy_from_slice(&0i32.to_le_bytes()); // declaring
        r[16..20].copy_from_slice(&parent.to_le_bytes()); // parent
        let (fs, ms, mc, fc, bf, tk) = if v38 {
            (28usize, 32, 60, 64, 76, 80)
        } else {
            (32, 36, 64, 68, 80, 84)
        };
        r[fs..fs + 4].copy_from_slice(&field_start.to_le_bytes());
        r[ms..ms + 4].copy_from_slice(&method_start.to_le_bytes());
        r[mc..mc + 2].copy_from_slice(&(method_count as u16).to_le_bytes());
        r[fc..fc + 2].copy_from_slice(&(field_count as u16).to_le_bytes());
        r[bf..bf + 4].copy_from_slice(&0u32.to_le_bytes()); // bitfield
        r[tk..tk + 4].copy_from_slice(&token.to_le_bytes());
        tds.extend_from_slice(&r);
    };
    let mut tds = Vec::new();
    td(s_player, s_ns, 1, 0, 2, 0, 1, 0x0200_0001, &mut tds); // Game.Player
    td(s_mono, s_mono_ns, -1, 0, 0, 0, 0, 0x0200_0002, &mut tds); // UnityEngine.MonoBehaviour

    // images (40 bytes for both): name, assemblyIndex, typeStart, typeCount, ...
    let mut images = Vec::new();
    for w in [s_dll as u32, 0, 0, 2, 0, 0, 0, 1, 0, 0] {
        images.extend_from_slice(&w.to_le_bytes());
    }

    // assemble: header, then tables
    let header_len = 8 + 31 * stride;
    let mut md = vec![0u8; header_len];
    md[0..4].copy_from_slice(&0xFAB1_1BAFu32.to_le_bytes());
    md[4..8].copy_from_slice(&ver.to_le_bytes());
    let mut at = header_len;
    let place = |data: &[u8], md: &mut Vec<u8>, at: &mut usize| -> usize {
        md.resize(*at + data.len(), 0);
        md[*at..*at + data.len()].copy_from_slice(data);
        let start = *at;
        *at += data.len().max(1);
        start
    };
    let lits_at = place(&lit_recs, &mut md, &mut at);
    let ldata_at = place(&lits_data, &mut md, &mut at);
    let strings_at = place(&strings, &mut md, &mut at);
    let methods_at = place(&methods, &mut md, &mut at);
    let fields_at = place(&fields, &mut md, &mut at);
    let tds_at = place(&tds, &mut md, &mut at);
    let images_at = place(&images, &mut md, &mut at);
    let counts = [
        (0usize, lits_at, lit_recs.len(), literals.len()), // LITERALS
        (1, ldata_at, lits_data.len(), 0),                 // LITERAL_DATA
        (2, strings_at, strings.len(), 0),                 // STRINGS
        (5, methods_at, methods.len(), 1),                 // METHODS
        (11, fields_at, fields.len(), 2),                  // FIELDS
        (12, 0, 0, 0),                                     // GENERIC_PARAMS
        (19, tds_at, tds.len(), 2),                        // TYPEDEFS
        (20, images_at, images.len(), 1),                  // IMAGES
    ];
    for (i, off, size, count) in counts {
        let o = 8 + i * stride;
        md[o..o + 4].copy_from_slice(&(off as u32).to_le_bytes());
        md[o + 4..o + 8].copy_from_slice(&(size as u32).to_le_bytes());
        if v38 {
            md[o + 8..o + 12].copy_from_slice(&(count as u32).to_le_bytes());
        }
    }
    md
}

/// A flat dumped arm32 libil2cpp image: the ".dll" name, a module struct, a method
/// pointer table (Thumb bit set), the metadata registration with types / field offsets /
/// sizes, a Unity version string — all found by signature, none by symbols.
fn arm32_dump() -> Vec<u8> {
    let mut so = vec![0u8; 0x800];
    let put = |so: &mut [u8], at: usize, b: &[u8]| {
        so[at..at + b.len()].copy_from_slice(b);
    };
    put(&mut so, 0x100, b"Assembly-CSharp.dll\0");
    put(&mut so, 0x120, b"2022.3.16f1\0");
    // module: name ptr, count, table ptr (arm32: 4-byte pointers)
    put(&mut so, 0x200, &0x100u32.to_le_bytes());
    put(&mut so, 0x204, &1u32.to_le_bytes());
    put(&mut so, 0x208, &0x210u32.to_le_bytes());
    // method 0: entry 0x1001 (Thumb)
    put(&mut so, 0x210, &0x1001u32.to_le_bytes());
    // code at 0x1000: thumb LDR r0, [pc, #0] then a BL pair
    so.resize(0x1080, 0);
    put(&mut so, 0x1000, &[0x00, 0x48]); // LDR r0, [pc, #0] -> pool at 0x1004 (little-endian halfword 0x4800)
    put(&mut so, 0x1004, &0x500u32.to_le_bytes()); // pool word: metadata slot address
    put(&mut so, 0x1008, &[0x00, 0xf0, 0x08, 0xf8]); // BL +16 (J1=J2=1, imm11=8)
    put(&mut so, 0x100c, &[0x00, 0xbf]); // nop
    put(&mut so, 0x500, &(5u32 << 29 | 1).to_le_bytes()); // literal slot: kind 5, index 0
    // Il2CppMetadataRegistration: 16 4-byte slots, the anchor is slot 12 (typedef count 2)
    let regs: [u32; 16] = {
        let mut r = [0u32; 16];
        r[6] = 4; // numTypes
        r[7] = 0x400; // types ptr
        r[10] = 2; // fieldOffsetsCount
        r[11] = 0x520; // fieldOffsets ptr
        r[12] = 2; // typeDefinitionsSizesCount (the anchor value)
        r[13] = 0x600; // sizes ptr
        r
    };
    for (i, v) in regs.iter().enumerate() {
        put(&mut so, 0x300 + i * 4, &v.to_le_bytes());
    }
    // types array: 4 pointers to Il2CppType structs
    for (i, at) in [0x410u32, 0x420, 0x430, 0x440].iter().enumerate() {
        put(&mut so, 0x400 + i * 4, &at.to_le_bytes());
    }
    let ty = |so: &mut [u8], at: usize, data: u32, ty_: u32| {
        put(so, at, &data.to_le_bytes());
        put(so, at + 4, &(ty_ << 16).to_le_bytes());
    };
    ty(&mut so, 0x410, 0, 0x12); // CLASS Game.Player
    ty(&mut so, 0x420, 1, 0x12); // CLASS UnityEngine.MonoBehaviour
    ty(&mut so, 0x430, 0, 0x08); // int
    ty(&mut so, 0x440, 0x448, 0x1d); // SZARRAY -> element at 0x448
    ty(&mut so, 0x448, 0, 0x08); // int
    // fieldOffsets[0] -> {0x18, 0x1C}; fieldOffsets[1] = null
    put(&mut so, 0x520, &0x530u32.to_le_bytes());
    put(&mut so, 0x524, &0u32.to_le_bytes());
    put(&mut so, 0x530, &0x18u32.to_le_bytes());
    put(&mut so, 0x534, &0x1cu32.to_le_bytes());
    // sizes[0] -> {instance 0x20, native 0x20}; sizes[1] = null
    put(&mut so, 0x600, &0x610u32.to_le_bytes());
    put(&mut so, 0x604, &0u32.to_le_bytes());
    put(&mut so, 0x610, &0x20u32.to_le_bytes());
    put(&mut so, 0x614, &0x20u32.to_le_bytes());
    so
}

#[test]
fn v31_arm32_flat_dump_end_to_end() {
    let md = build_metadata(31);
    let so = arm32_dump();
    let g = Game::new(&md, so, Some("armeabi-v7a".into()), false).unwrap();
    assert_eq!(g.meta_ver, 31);
    assert_eq!(g.arch, Arch::Arm32);
    assert!(g.flat);
    assert_eq!(g.methods.len(), 1);
    let m = &g.methods[0];
    assert_eq!(m.name, "Game.Player::get_health");
    assert_eq!(m.addr, 0x1000); // Thumb bit cleared
    assert!(m.thumb);
    assert_eq!(m.image, "Assembly-CSharp.dll");
    // the version string was found in the dumped image
    assert_eq!(g.unity, Some(("2022.3.16f1".to_string(), false)));
    // literals: v31 {length, dataIndex} records
    assert_eq!(g.literals, vec!["hello il2cpp", "world"]);
    // the method's own code: the thumb scan sees the literal use and the direct call
    let (lits, calls) = g.scan(0x1000, g.end_of(0x1000), true);
    assert_eq!(lits, vec![(0x1000u64, 0usize)]);
    assert_eq!(calls, vec![(0x1008u64, 0x101cu64)]);
}

#[test]
fn v31_arm32_dump_classes() {
    let g = Game::new(&build_metadata(31), arm32_dump(), None, true).unwrap();
    let regs = g.regs.as_ref().expect("registration found by signature");
    assert_eq!(regs.addr, 0x300);
    assert_eq!(regs.num_types, 4);
    let player = g.classes.iter().find(|c| c.name == "Game.Player").unwrap();
    assert_eq!(player.image, "Assembly-CSharp.dll");
    assert_eq!(player.parent.as_deref(), Some("UnityEngine.MonoBehaviour"));
    assert_eq!(player.size, Some(0x20));
    assert_eq!(player.fields.len(), 2);
    assert_eq!(player.fields[0].name, "health");
    assert_eq!(player.fields[0].type_name, "int");
    assert_eq!(player.fields[0].offset, Some(0x18));
    assert_eq!(player.fields[1].name, "position");
    assert_eq!(player.fields[1].type_name, "int[]");
    assert_eq!(player.fields[1].offset, Some(0x1c));
    let mono = g
        .classes
        .iter()
        .find(|c| c.name == "UnityEngine.MonoBehaviour")
        .unwrap();
    assert_eq!(mono.fields.len(), 0);
}

#[test]
fn v31_metadata_is_xor_protected() {
    let md = build_metadata(31);
    // whole-file single-byte XOR: magic and version decode, the parse succeeds
    let xored: Vec<u8> = md.iter().map(|&b| b ^ 0x5a).collect();
    let g = Game::new(&xored, arm32_dump(), None, false).unwrap();
    assert!(g.protected.as_deref().unwrap().contains("5a"));
    assert_eq!(g.meta_ver, 31);
    assert_eq!(g.methods.len(), 1);
}

#[test]
fn v31_literal_blob_is_xor_protected() {
    let mut md = build_metadata(31);
    // xor just the literal data blob (section 1's offset/size in the header)
    let at = u(&md, 16, 4) as usize;
    let len = u(&md, 20, 4) as usize;
    for b in &mut md[at..at + len] {
        *b ^= 0xa5;
    }
    let g = Game::new(&md, arm32_dump(), None, false).unwrap();
    assert!(g.protected.as_deref().unwrap().contains("string-literal"));
    assert_eq!(g.literals, vec!["hello il2cpp", "world"]);
}

#[test]
fn unsupported_version_is_rejected() {
    let mut md = build_metadata(31);
    md[4..8].copy_from_slice(&21u32.to_le_bytes());
    let Err(e) = Game::new(&md, arm32_dump(), None, false) else {
        panic!("v21 must be rejected")
    };
    assert!(e.contains("v21"), "{e}");
}

// ---------------- the pre-v38 families: v24.0 / v24.1 / v24.2 / v24.4 / v27 / v29 ----------------
// Same 2-class game as build_metadata(31) — Game.Player with fields health:int and
// position:int[] and two methods, plus a second, empty image — but with each family's
// record layouts, exactly as Il2CppDumper's MetadataClass.cs [Version] attributes place
// them. Header lengths double as the subversion signal (the first section sits at 248
// for v24.0, 272 for v24.1, 264 for v24.2+; v27-v29 headers are 256).
fn build_meta_pre38(ver: u32, sub: u8) -> Vec<u8> {
    let (
        td_rec,
        td_parent,
        td_fs,
        td_ms,
        td_mc,
        td_fc,
        td_bit,
        td_tok,
        m_rec,
        m_tok,
        m_midx,
        f_rec,
        f_tok,
        i_rec,
    ) = match (ver, sub) {
        (24, 0) => (
            104,
            24,
            48,
            52,
            80,
            84,
            96,
            100,
            56,
            44,
            Some(24usize),
            16,
            12,
            32,
        ),
        (24, 1) => (100, 20, 44, 48, 76, 80, 92, 96, 52, 40, Some(20), 12, 8, 40),
        (24, _) => (92, 20, 36, 40, 68, 72, 84, 88, 32, 20, None, 12, 8, 40),
        (27, _) | (29, _) => (88, 16, 32, 36, 64, 68, 80, 84, 32, 20, None, 12, 8, 40),
        _ => panic!("not a pre-v38 family"),
    };
    let mut strings = Vec::new();
    let sid = |s: &str, strings: &mut Vec<u8>| {
        let at = strings.len() as u64;
        strings.extend_from_slice(s.as_bytes());
        strings.push(0);
        at
    };
    let (s_dll, s_second, s_mono_ns) = (
        sid("Assembly-CSharp.dll", &mut strings),
        sid("Second.dll", &mut strings),
        sid("UnityEngine", &mut strings),
    );
    let (s_ns, s_player) = (sid("Game", &mut strings), sid("Player", &mut strings));
    let (s_health, s_position) = (sid("health", &mut strings), sid("position", &mut strings));
    let (s_counter, s_max) = (sid("counter", &mut strings), sid("MAX", &mut strings));
    let (s_get, s_add, s_mono) = (
        sid("get_health", &mut strings),
        sid("add_health", &mut strings),
        sid("MonoBehaviour", &mut strings),
    );

    let literals = ["hello il2cpp", "world"];
    let mut lits_data = Vec::new();
    let mut lits = Vec::new();
    for l in literals {
        lits.extend_from_slice(&(l.len() as u32).to_le_bytes());
        lits.extend_from_slice(&(lits_data.len() as u32).to_le_bytes());
        lits_data.extend_from_slice(l.as_bytes());
    }

    // fields: name, typeIndex, [customAttributeIndex for v24.0], token. counter is a
    // static int and MAX a const int (their attrs live in the binary's Il2CppType)
    let mut fields = Vec::new();
    for (name, ty, tok) in [
        (s_health, 2u32, 0x0400_0001u32),
        (s_position, 3, 0x0400_0002),
        (s_counter, 4, 0x0400_0003),
        (s_max, 5, 0x0400_0004),
    ] {
        let mut r = vec![0u8; f_rec];
        r[0..4].copy_from_slice(&(name as u32).to_le_bytes());
        r[4..8].copy_from_slice(&ty.to_le_bytes());
        r[f_tok..f_tok + 4].copy_from_slice(&tok.to_le_bytes());
        fields.extend_from_slice(&r);
    }

    // methods: name, declaringType, returnType, parameterStart, [customAttributeIndex
    // v24.0], genericContainerIndex, [methodIndex + invoker + delegateWrapper + rgctx x2
    // <= v24.1], token, flags, iflags, slot, parameterCount
    let mut methods = Vec::new();
    for (mi, name, tok) in [
        (0i32, s_get as u32, 0x0600_0001u32),
        (1, s_add as u32, 0x0600_0002),
    ] {
        let mut r = vec![0xffu8; m_rec];
        r[0..4].copy_from_slice(&name.to_le_bytes());
        r[4..8].copy_from_slice(&0u32.to_le_bytes()); // declaringType
        r[8..12].copy_from_slice(&2u32.to_le_bytes()); // returnType: int
        r[12..16].copy_from_slice(&0xffff_ffffu32.to_le_bytes()); // parameterStart
        if let Some(o) = m_midx {
            r[o..o + 4].copy_from_slice(&mi.to_le_bytes());
        }
        r[m_tok..m_tok + 4].copy_from_slice(&tok.to_le_bytes());
        methods.extend_from_slice(&r);
    }

    // typedefs: -1 by default, then the fields this code reads at the family offsets.
    // byval points at the class's own entry in the binary's types table (the anchor the
    // standalone types scan validates against).
    let byval_off = match (ver, sub) {
        (24, 0) => 12,
        _ => 8,
    };
    let td_rec_build = |name: u64,
                        ns: u64,
                        byval: u32,
                        parent: i32,
                        fs: u32,
                        fc: u32,
                        ms: u32,
                        mc: u32,
                        tok: u32|
     -> Vec<u8> {
        let mut r = vec![0xffu8; td_rec];
        r[0..4].copy_from_slice(&(name as u32).to_le_bytes());
        r[4..8].copy_from_slice(&(ns as u32).to_le_bytes());
        r[byval_off..byval_off + 4].copy_from_slice(&byval.to_le_bytes());
        r[td_parent..td_parent + 4].copy_from_slice(&parent.to_le_bytes());
        r[td_fs..td_fs + 4].copy_from_slice(&fs.to_le_bytes());
        r[td_ms..td_ms + 4].copy_from_slice(&ms.to_le_bytes());
        r[td_mc..td_mc + 2].copy_from_slice(&(mc as u16).to_le_bytes());
        r[td_fc..td_fc + 2].copy_from_slice(&(fc as u16).to_le_bytes());
        r[td_bit..td_bit + 4].copy_from_slice(&0u32.to_le_bytes()); // bitfield: a plain class
        r[td_tok..td_tok + 4].copy_from_slice(&tok.to_le_bytes());
        r.to_vec()
    };
    let mut tds = Vec::new();
    tds.extend(td_rec_build(s_player, s_ns, 0, 1, 0, 4, 0, 2, 0x0200_0001));
    tds.extend(td_rec_build(
        s_mono,
        s_mono_ns,
        1,
        -1,
        0,
        0,
        0,
        0,
        0x0200_0002,
    ));

    // two images: the token check that tells v24.0 from v24.1 needs a second record
    let mut images = Vec::new();
    for (name, first, count) in [(s_dll, 0u32, 2u32), (s_second, 2, 0)] {
        let mut r = vec![0xffu8; i_rec];
        r[0..4].copy_from_slice(&(name as u32).to_le_bytes());
        r[4..8].copy_from_slice(&0u32.to_le_bytes()); // assemblyIndex
        r[8..12].copy_from_slice(&first.to_le_bytes()); // typeStart
        r[12..16].copy_from_slice(&count.to_le_bytes()); // typeCount
        r[16..20].copy_from_slice(&0u32.to_le_bytes()); // exportedTypeStart
        r[20..24].copy_from_slice(&0u32.to_le_bytes()); // exportedTypeCount: 0 (breaks
        // the v24.0-stride token read on a real v24.1 file)
        r[24..28].copy_from_slice(&0xffff_ffffu32.to_le_bytes()); // entryPointIndex
        r[28..32].copy_from_slice(&1u32.to_le_bytes()); // token
        images.extend_from_slice(&r);
    }

    // header: the length itself is the subversion signal (248 / 272 / 264 / 256)
    let pairs = match (ver, sub) {
        (24, 0) => 30,
        (24, 1) => 33,
        (24, _) => 32,
        _ => 31,
    };
    let mut md = vec![0u8; 8 + pairs * 8];
    md[0..4].copy_from_slice(&0xFAB1_1BAFu32.to_le_bytes());
    md[4..8].copy_from_slice(&ver.to_le_bytes());
    let mut at = md.len();
    let place = |data: &[u8], md: &mut Vec<u8>, at: &mut usize| -> usize {
        md.resize(*at + data.len(), 0);
        md[*at..*at + data.len()].copy_from_slice(data);
        let start = *at;
        *at += data.len().max(1);
        start
    };
    let lits_at = place(&lits, &mut md, &mut at);
    let ldata_at = place(&lits_data, &mut md, &mut at);
    let strings_at = place(&strings, &mut md, &mut at);
    let methods_at = place(&methods, &mut md, &mut at);
    let fields_at = place(&fields, &mut md, &mut at);
    let tds_at = place(&tds, &mut md, &mut at);
    let images_at = place(&images, &mut md, &mut at);
    // v24.2+ assembly records: 68 bytes through 24.3, 64 from 24.4 (the discriminator)
    let asm_at = if ver == 24 {
        let rec = if sub >= 4 { 64 } else { 68 };
        let bytes = vec![0xffu8; rec * 2];
        place(&bytes, &mut md, &mut at)
    } else {
        0
    };
    // usage lists/pairs (<= v24.5): one pair mapping usages slot 1 -> literal 0
    let (lists_at, pairs_at) = if ver == 24 {
        let mut lists = 0u32.to_le_bytes().to_vec(); // start: 0
        lists.extend_from_slice(&1u32.to_le_bytes()); // count: 1
        let mut pair = 1u32.to_le_bytes().to_vec(); // destinationIndex: 1
        pair.extend_from_slice(&(5u32 << 29).to_le_bytes()); // kind 5, literal 0
        (
            place(&lists, &mut md, &mut at),
            place(&pair, &mut md, &mut at),
        )
    } else {
        (0, 0)
    };
    let set = |i: usize, off: usize, size: usize, md: &mut Vec<u8>| {
        let o = 8 + i * 8;
        md[o..o + 4].copy_from_slice(&(off as u32).to_le_bytes());
        md[o + 4..o + 8].copy_from_slice(&(size as u32).to_le_bytes());
    };
    set(0, lits_at, lits.len(), &mut md);
    set(1, ldata_at, lits_data.len(), &mut md);
    set(2, strings_at, strings.len(), &mut md);
    set(5, methods_at, methods.len(), &mut md);
    set(11, fields_at, fields.len(), &mut md);
    set(12, 0, 0, &mut md);
    set(19, tds_at, tds.len(), &mut md);
    let images_idx = if ver == 24 && sub <= 1 {
        RGCTX_IMAGES
    } else {
        IMAGES
    };
    set(images_idx, images_at, images.len(), &mut md);
    if ver == 24 {
        // usage lists/pairs (<= v24.5) at the family's header indices
        let (li, pi) = if sub <= 1 {
            (RGCTX_USAGE_LISTS, RGCTX_USAGE_PAIRS)
        } else {
            (USAGE_LISTS, USAGE_PAIRS)
        };
        set(li, lists_at, 8, &mut md);
        set(pi, pairs_at, 8, &mut md);
        // assembly records (their size tells 24.4 apart) — only the v24.2+ header has the
        // assemblies pair at 21 (v24.0/24.1 carry rgctx there and this code never reads them)
        if sub >= 2 {
            let size = (if sub >= 4 { 64 } else { 68 }) * 2;
            set(ASSEMBLIES, asm_at, size, &mut md);
        }
    }
    md
}

/// The flat dumped arm32 image for the pre-v38 families: the (count, table) pair of the
/// flat method array (v24.0/24.1) and a code-gen module (v24.2+), two Thumb methods, the
/// metadata registration with metadataUsages (pre-27), a literal slot, Unity version.
fn arm32_dump_pre38() -> Vec<u8> {
    let mut so = vec![0u8; 0x900];
    let put = |so: &mut [u8], at: usize, b: &[u8]| {
        so[at..at + b.len()].copy_from_slice(b);
    };
    put(&mut so, 0x100, b"Assembly-CSharp.dll\0");
    put(&mut so, 0x120, b"2019.4.1f1\0");
    put(&mut so, 0x140, b"Second.dll\0");
    // the flat method array's (count, table) pair — before the module's (count, table)
    // shape so the scan finds it first
    put(&mut so, 0x1c0, &2u32.to_le_bytes());
    put(&mut so, 0x1c4, &0x1d0u32.to_le_bytes());
    put(&mut so, 0x1d0, &0x1001u32.to_le_bytes());
    put(&mut so, 0x1d4, &0x1021u32.to_le_bytes());
    // code-gen module (the v24.2+ path): name ptr, count, method table
    put(&mut so, 0x200, &0x100u32.to_le_bytes());
    put(&mut so, 0x204, &2u32.to_le_bytes());
    put(&mut so, 0x208, &0x210u32.to_le_bytes());
    put(&mut so, 0x210, &0x1001u32.to_le_bytes());
    put(&mut so, 0x214, &0x1021u32.to_le_bytes());
    // method bodies: Thumb LDR r0, [pc, #0] loading a pool word. Method 0's pool word
    // points at the lazy literal slot (the v27+ pattern); method 1's at a metadataUsages
    // slot (the pre-27 pattern: the slot is zero until the runtime resolves it)
    so.resize(0x1080, 0);
    put(&mut so, 0x1000, &[0x00, 0x48]); // LDR r0, [pc, #0] -> pool at 0x1004
    put(&mut so, 0x1004, &0x500u32.to_le_bytes()); // pool word: metadata slot address
    put(&mut so, 0x1008, &[0x00, 0xbf]); // nop
    put(&mut so, 0x1020, &[0x00, 0x48]);
    put(&mut so, 0x1024, &0x804u32.to_le_bytes()); // usages slot 1 = 0x800 + 1*4
    // the literal slot: v27+ lazy pattern, kind 5 index 0
    put(&mut so, 0x500, &(5u32 << 29 | 1).to_le_bytes());
    // Il2CppMetadataRegistration: 16 4-byte slots; the anchor is slot 12 (td count 2).
    // Slots 14/15: metadataUsagesCount / metadataUsages (pre-27)
    let regs: [u32; 16] = {
        let mut r = [0u32; 16];
        r[6] = 6; // numTypes
        r[7] = 0x400; // types ptr
        r[10] = 2; // fieldOffsetsCount
        r[11] = 0x520; // fieldOffsets ptr
        r[12] = 2; // typeDefinitionsSizesCount (anchor)
        r[13] = 0x600; // sizes ptr
        r[14] = 8; // metadataUsagesCount
        r[15] = 0x800; // metadataUsages ptr
        r
    };
    for (i, v) in regs.iter().enumerate() {
        put(&mut so, 0x300 + i * 4, &v.to_le_bytes());
    }
    // the usages array: zeroed slots (the runtime resolves them lazily)
    // types array (6 entries at 0x400-0x418): Player (class), MonoBehaviour (class), int,
    // int[], int with FIELD_ATTRIBUTE_STATIC attrs 0x10, int with LITERAL (const) attrs
    // 0x40 — a field's flags live in its type's attrs. Structs follow at 0x430+.
    let types: [u32; 6] = [0x430, 0x438, 0x440, 0x448, 0x450, 0x458];
    for (i, at) in types.iter().enumerate() {
        put(&mut so, 0x400 + i * 4, &at.to_le_bytes());
    }
    let ty = |so: &mut [u8], at: usize, data: u32, ty_: u32| {
        put(so, at, &data.to_le_bytes());
        put(so, at + 4, &(ty_ << 16).to_le_bytes());
    };
    let ty_attrs = |so: &mut [u8], at: usize, data: u32, ty_: u32, attrs: u32| {
        put(so, at, &data.to_le_bytes());
        put(so, at + 4, &((ty_ << 16) | attrs).to_le_bytes());
    };
    ty(&mut so, 0x430, 0, 0x12); // CLASS Game.Player
    ty(&mut so, 0x438, 1, 0x12); // CLASS UnityEngine.MonoBehaviour
    ty(&mut so, 0x440, 0, 0x08); // int
    ty(&mut so, 0x448, 0x460, 0x1d); // SZARRAY -> element at 0x460
    ty_attrs(&mut so, 0x450, 0, 0x08, 0x10); // int + FIELD_ATTRIBUTE_STATIC
    ty_attrs(&mut so, 0x458, 0, 0x08, 0x40); // int + FIELD_ATTRIBUTE_LITERAL (const)
    ty(&mut so, 0x460, 0, 0x08); // int (the array element)
    put(&mut so, 0x520, &0x530u32.to_le_bytes());
    put(&mut so, 0x524, &0u32.to_le_bytes());
    for (i, v) in [0x18u32, 0x1c, 0x0, 0xffff_ffff].iter().enumerate() {
        put(&mut so, 0x530 + i * 4, &v.to_le_bytes());
    }
    put(&mut so, 0x600, &0x610u32.to_le_bytes());
    put(&mut so, 0x604, &0u32.to_le_bytes());
    put(&mut so, 0x610, &0x20u32.to_le_bytes());
    put(&mut so, 0x614, &0x20u32.to_le_bytes());
    so
}

#[test]
fn v240_flat_method_array_end_to_end() {
    let g = Game::new(&build_meta_pre38(24, 0), arm32_dump_pre38(), None, false).unwrap();
    assert_eq!(g.meta_ver, 24);
    assert_eq!(g.meta_detail, "24.0");
    assert_eq!(g.arch, Arch::Arm32);
    // both method definitions resolved through the flat array (methodIndex, not tokens)
    assert_eq!(g.methods.len(), 2);
    assert_eq!(g.methods[0].name, "Game.Player::get_health");
    assert_eq!(g.methods[0].addr, 0x1000);
    assert_eq!(g.methods[1].name, "Game.Player::add_health");
    assert_eq!(g.methods[1].addr, 0x1020);
    assert!(g.methods.iter().all(|m| m.thumb));
    assert_eq!(g.unity, Some(("2019.4.1f1".to_string(), false)));
    assert_eq!(g.literals, vec!["hello il2cpp", "world"]);
}

#[test]
fn v241_flat_method_array_end_to_end() {
    let g = Game::new(&build_meta_pre38(24, 1), arm32_dump_pre38(), None, false).unwrap();
    assert_eq!(g.meta_detail, "24.1");
    assert_eq!(g.methods.len(), 2);
    assert_eq!(g.methods[1].addr, 0x1020);
}

#[test]
fn v242_module_methods_and_sub_detection() {
    let g = Game::new(&build_meta_pre38(24, 2), arm32_dump_pre38(), None, false).unwrap();
    assert_eq!(g.meta_detail, "24.2");
    // v24.2+: the module table indexed by the method token
    assert_eq!(g.methods.len(), 2);
    assert_eq!(g.methods[0].name, "Game.Player::get_health");
    assert_eq!(g.methods[0].addr, 0x1000);
    assert_eq!(g.methods[1].name, "Game.Player::add_health");
    assert_eq!(g.methods[1].addr, 0x1020);
}

#[test]
fn v244_assembly_records_detected() {
    // 64-byte assembly records (24.4+) instead of 68-byte (24.2/24.3): the sub flips
    let g = Game::new(&build_meta_pre38(24, 4), arm32_dump_pre38(), None, false).unwrap();
    assert_eq!(g.meta_detail, "24.4");
    assert_eq!(g.methods.len(), 2);
}

#[test]
fn v27_and_v29_parse_end_to_end() {
    for ver in [27u32, 29] {
        let g = Game::new(&build_meta_pre38(ver, 0), arm32_dump_pre38(), None, false).unwrap();
        assert_eq!(g.meta_ver, ver);
        assert_eq!(g.meta_detail, ver.to_string());
        assert_eq!(g.methods.len(), 2, "v{ver} methods");
        assert_eq!(g.methods[0].name, "Game.Player::get_health");
        assert_eq!(g.methods[0].addr, 0x1000);
        assert!(g.methods[1].thumb);
    }
}

#[test]
fn pre27_literals_through_usages_slots() {
    // v24.2 code loads the usages slot's address; the slot is zero until the runtime
    // resolves it, so the mapping comes from the metadata usage pairs
    let g = Game::new(&build_meta_pre38(24, 2), arm32_dump_pre38(), None, false).unwrap();
    assert_eq!(g.regs.as_ref().unwrap().metadata_usages, 0x800);
    // method 1's pool word holds the usages slot 1 address (0x804) -> literal 0 via the pairs
    let (lits, _) = g.scan(0x1020, 0x1028, true);
    assert_eq!(
        lits,
        vec![(0x1020u64, 0usize)],
        "the usages map resolves the slot"
    );
    // and the v27+ lazy slot (method 0's pool word) still resolves directly
    let (lits, _) = g.scan(0x1000, 0x1008, true);
    assert_eq!(lits, vec![(0x1000u64, 0usize)]);
}

#[test]
fn v38_metadata_still_parses() {
    // the Unity 6 path: 12-byte triple headers, dynamic widths all 4 (the common case),
    // u32 literal offsets — the shipped formulas must keep working
    let g = Game::new(&build_metadata(38), arm32_dump(), None, false).unwrap();
    assert_eq!(g.meta_ver, 38);
    assert_eq!(g.methods.len(), 1);
    assert_eq!(g.methods[0].name, "Game.Player::get_health");
    assert_eq!(g.methods[0].addr, 0x1000);
    // v38 literal table: u32 offsets, the last string runs to the blob's end
    assert_eq!(g.literals, vec!["hello il2cpp", "world"]);
}

#[test]
fn pair_headers_count_from_sizes() {
    // v31: section counts derive from size / record size
    let meta = Meta::parse(&build_metadata(31)).unwrap();
    assert_eq!(meta.sec[TYPEDEFS].2, 2); // 176 / 88
    assert_eq!(meta.sec[METHODS].2, 1); // 36 / 36
    assert_eq!(meta.sec[FIELDS].2, 2); // 24 / 12
    assert_eq!(meta.sec[IMAGES].2, 1); // 40 / 40
    assert_eq!(meta.sec[LITERALS].2, 2); // 16 / 8
}

#[test]
fn arm32_scan_decoders() {
    // ARM mode: LDR r0, [pc, #imm] loading the slot, MOVW/MOVT building the index, BL
    let mut so = vec![0u8; 0x100];
    let put = |so: &mut [u8], at: usize, b: &[u8]| so[at..at + b.len()].copy_from_slice(b);
    put(&mut so, 0, &0xe59f_0010u32.to_le_bytes()); // LDR r0, [pc, #16] -> pool at 8+16
    put(&mut so, 4, &0xe300_0001u32.to_le_bytes()); // MOVW r0, #0x0001
    put(&mut so, 8, &0xe34a_0000u32.to_le_bytes()); // MOVT r0, #0xA000 -> 0xA0000001
    put(&mut so, 12, &0xeb00_0002u32.to_le_bytes()); // BL +2 words
    put(&mut so, 16, &0xe1a0_0000u32.to_le_bytes()); // nop
    put(&mut so, 20, &0xe1a0_0000u32.to_le_bytes()); // nop
    put(&mut so, 24, &0x40u32.to_le_bytes()); // pool word: slot address
    put(&mut so, 0x40, &(5u32 << 29 | 1).to_le_bytes()); // literal slot: kind 5, index 0
    let g = Game::new(&build_metadata(31), so, None, false).unwrap();
    let (lits, calls) = g.scan(0, 0x1c, false);
    // the pool word holds the slot's address; the slot holds the lazy literal index
    assert!(lits.contains(&(0u64, 0usize)), "{lits:?}");
    // the MOVW/MOVT pair built the index directly
    assert!(lits.contains(&(8u64, 0usize)), "{lits:?}");
    assert_eq!(calls, vec![(12u64, 28u64)]);
}

#[test]
fn thumb_scan_decoders() {
    // LDR r0, [pc, #0] (0x4800): pool at (0+4)&!3 -> the slot's address
    let mut so = vec![0u8; 0x60];
    let put = |so: &mut [u8], at: usize, b: &[u8]| so[at..at + b.len()].copy_from_slice(b);
    put(&mut so, 0, &[0x00, 0x48]); // LDR r0, [pc, #0]
    put(&mut so, 4, &0x40u32.to_le_bytes());
    put(&mut so, 0x40, &(5u32 << 29 | 1).to_le_bytes()); // literal slot: kind 5, index 0
    let g = Game::new(&build_metadata(31), so, None, false).unwrap();
    let (lits, _) = g.scan(0, 4, true);
    assert_eq!(lits, vec![(0u64, 0usize)]);
    // BL pair: S=0, imm10=0, imm11=8, J1=J2=1 -> I1=I2=0 -> +16
    let mut so2 = vec![0u8; 0x10];
    so2[0..2].copy_from_slice(&[0x00, 0xf0]);
    so2[2..4].copy_from_slice(&[0x08, 0xf8]);
    let g2 = Game::new(&build_metadata(31), so2, None, false).unwrap();
    let (_, calls) = g2.scan(0, 4, true);
    assert_eq!(calls, vec![(0u64, 20u64)]);
}

/// A flat dumped libil2cpp image around one method at 0x1000: the ".dll" name, a
/// module struct and its method table — so the game has the arch the caller asks for
/// (a dump without a method falls back to the other arch) and the code bytes land in
/// a method the aob/scan decoders can work on.
fn game_with_code(arm64: bool, thumb: bool, code: &[u8]) -> Game {
    let mut so = vec![0u8; 0x2200];
    let put = |so: &mut [u8], at: usize, b: &[u8]| so[at..at + b.len()].copy_from_slice(b);
    put(&mut so, 0x100, b"Assembly-CSharp.dll\0");
    put(&mut so, 0x120, b"2022.3.16f1\0");
    let entry = 0x1000u64 + thumb as u64;
    if arm64 {
        put(&mut so, 0x200, &0x100u64.to_le_bytes()); // module name ptr
        put(&mut so, 0x208, &1u64.to_le_bytes()); // method count
        put(&mut so, 0x210, &0x218u64.to_le_bytes()); // method table ptr
        put(&mut so, 0x218, &entry.to_le_bytes());
    } else {
        put(&mut so, 0x200, &0x100u32.to_le_bytes());
        put(&mut so, 0x204, &1u32.to_le_bytes());
        put(&mut so, 0x208, &0x218u32.to_le_bytes());
        put(&mut so, 0x218, &(entry as u32).to_le_bytes());
    }
    put(&mut so, 0x1000, code);
    Game::new(&build_metadata(31), so, None, false).unwrap()
}

#[test]
fn aob_masks_immediates() {
    // arm64: adrp (imm bits in every byte), ldr (no immediate, kept), bl (imm26)
    let mut code = Vec::new();
    code.extend(0x9000_0001u32.to_le_bytes()); // adrp x1, ... (page imm)
    code.extend(0xf940_0021u32.to_le_bytes()); // ldr x1, [x1]
    code.extend(0x9400_0002u32.to_le_bytes()); // bl +8
    let g = game_with_code(true, false, &code);
    assert_eq!(g.arch, Arch::Arm64);
    let m = &g.methods[0];
    assert_eq!(m.addr, 0x1000);
    let pattern = g.aob(m, 12).unwrap();
    let parts: Vec<&str> = pattern.split(' ').collect();
    assert_eq!(parts.len(), 12);
    // adrp: immediate bits reach every byte -> fully masked
    assert_eq!(&parts[0..4], ["??", "??", "??", "??"]);
    // ldr: no immediate -> kept whole (file byte order)
    assert_eq!(&parts[4..8], ["21", "00", "40", "F9"]);
    // bl: imm26 -> all bytes masked (bit 25:24 leak into byte 3)
    assert_eq!(&parts[8..12], ["??", "??", "??", "??"]);
}

#[test]
fn aob_arm_masks() {
    // ARM mode MOVW: imm12 and imm4 masked, cond+opcode kept
    let mut code = Vec::new();
    code.extend(0xe308_0233u32.to_le_bytes()); // MOVW r0, #0x8233
    let g = game_with_code(false, false, &code);
    assert_eq!(g.arch, Arch::Arm32);
    let m = &g.methods[0];
    assert!(!m.thumb);
    let pattern = g.aob(m, 4).unwrap();
    let parts: Vec<&str> = pattern.split(' ').collect();
    assert_eq!(parts[3], "E3"); // cond 1110 + 0011 opcode
    assert!(parts[0].contains('?')); // imm12
    assert_eq!(parts[2], "??"); // imm4 lives in byte 2's low nibble
    // Thumb MOVW: both halfwords carry immediate bits
    let g2 = game_with_code(false, true, &[0x40, 0xf2, 0x33, 0x03]);
    let m2 = &g2.methods[0];
    assert!(m2.thumb);
    assert_eq!(m2.addr, 0x1000);
    let pattern = g2.aob(m2, 4).unwrap();
    assert_eq!(pattern.split(' ').count(), 4);
    assert!(pattern.starts_with("??"));
}

#[test]
fn code_gen_module_array_found() {
    // a run of pointers to the known module in the data section: CodeRegistration's tail
    let mut so = arm32_dump();
    so.resize(0x800, 0);
    for i in 0..6u32 {
        let b = 0x200u32.to_le_bytes();
        so[0x700 + i as usize * 4..0x704 + i as usize * 4].copy_from_slice(&b);
    }
    let g = Game::new(&build_metadata(31), so, None, true).unwrap();
    assert_eq!(g.regs.as_ref().unwrap().code_gen_modules, 0x700);
}

#[test]
fn flat_dump_picks_the_arch_with_methods() {
    // the arm32 dump has one method; as arm64 the pointer widths misparse and none are
    // found, so the arch fallback lands on arm32
    let g = Game::new(&build_metadata(31), arm32_dump(), None, false).unwrap();
    assert_eq!(g.arch, Arch::Arm32);
    assert_eq!(g.methods.len(), 1);
}

#[test]
fn types_scan_and_computed_offsets_when_registration_missing() {
    // the registration is gone (no anchor slot holds the td count): the types table is
    // found by its own scan and the offsets/sizes come out of the layout engine
    let mut so = arm32_dump_pre38();
    // break the metadata-registration anchor (slot 12 at 0x330) and its arrays
    // break the metadata-registration anchor (slot 12 at 0x330)
    so[0x330..0x334].copy_from_slice(&0u32.to_le_bytes());
    let g = Game::new(&build_meta_pre38(24, 2), so, None, true).unwrap();
    assert!(g.regs.is_none(), "the anchor is gone");
    let player = g.classes.iter().find(|c| c.name == "Game.Player").unwrap();
    // health @ 8 (parent MonoBehaviour's computed size: 2-pointer header on arm32),
    // position @ 12 (int[] = pointer), size 16 — all marked computed
    assert_eq!(player.offsets, "computed");
    assert_eq!(player.size, Some(16));
    assert!(player.size_computed);
    assert_eq!(player.fields[0].name, "health");
    assert_eq!(player.fields[0].offset, Some(8));
    assert_eq!(player.fields[0].type_name, "int");
    assert!(!player.fields[0].static_);
    assert_eq!(player.fields[1].name, "position");
    assert_eq!(player.fields[1].offset, Some(12));
    assert_eq!(player.fields[1].type_name, "int[]");
    // static counter and const MAX have no instance storage
    assert_eq!(player.fields[2].name, "counter");
    assert!(player.fields[2].static_);
    assert_eq!(player.fields[2].offset, None);
    assert_eq!(player.fields[3].name, "MAX");
    assert!(player.fields[3].const_);
    // the parent still resolves through the scanned types table
    assert_eq!(player.parent.as_deref(), Some("UnityEngine.MonoBehaviour"));
}

#[test]
fn binary_offsets_mark_static_and_const() {
    // with the registration found, offsets come from the binary tables; statics carry
    // their static-area offset, a negative entry marks "no storage"
    let g = Game::new(&build_meta_pre38(24, 2), arm32_dump_pre38(), None, true).unwrap();
    assert!(g.regs.is_some());
    let player = g.classes.iter().find(|c| c.name == "Game.Player").unwrap();
    assert_eq!(player.offsets, "binary");
    assert_eq!(player.size, Some(0x20));
    assert!(!player.size_computed);
    assert_eq!(player.fields[0].offset, Some(0x18));
    assert!(!player.fields[0].static_);
    assert_eq!(player.fields[2].name, "counter");
    assert!(player.fields[2].static_);
    assert_eq!(player.fields[2].offset, Some(0));
    assert_eq!(player.fields[3].name, "MAX");
    assert!(player.fields[3].const_);
    assert_eq!(player.fields[3].offset, None);
}

#[test]
fn repeating_xor_metadata_is_decrypted() {
    let md = build_metadata(31);
    // a 4-byte key: the magic alone pins every key byte
    let key = [0x12u8, 0x34, 0xab, 0xcd];
    let xored: Vec<u8> = md
        .iter()
        .enumerate()
        .map(|(i, &b)| b ^ key[i % key.len()])
        .collect();
    let g = Game::new(&xored, arm32_dump(), None, false).unwrap();
    assert!(
        g.protected
            .as_deref()
            .unwrap()
            .contains("repeating 4-byte XOR key 1234abcd")
    );
    assert_eq!(g.meta_ver, 31);
    assert_eq!(g.methods.len(), 1);

    // a 6-byte key: the magic pins bytes 0..4, the version (31, upper bytes zero) pins 4..6
    let key6 = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66];
    let xored: Vec<u8> = md
        .iter()
        .enumerate()
        .map(|(i, &b)| b ^ key6[i % 6])
        .collect();
    let g = Game::new(&xored, arm32_dump(), None, false).unwrap();
    assert!(
        g.protected
            .as_deref()
            .unwrap()
            .contains("repeating 6-byte XOR key 112233445566"),
        "{:?}",
        g.protected
    );
    assert_eq!(g.meta_ver, 31);
}

#[test]
fn clamped_section_is_salvaged() {
    let mut md = build_metadata(31);
    // a runtime patch left the strings section claiming 0x10000000 bytes: clamped to the
    // file, noted in salvage, reported as not-ok in sections
    let o = 8 + STRINGS * 8 + 4;
    md[o..o + 4].copy_from_slice(&0x1000_0000u32.to_le_bytes());
    let g = Game::new(&md, arm32_dump(), None, true).unwrap();
    assert!(
        g.salvage
            .iter()
            .any(|s| s.contains("strings section runs past the file end"))
    );
    assert!(g.sections.iter().any(|s| s.name == "strings" && s.clamped));
    // the classes still come out: the table was clamped, not dropped
    assert!(g.classes.iter().any(|c| c.name == "Game.Player"));
    assert!(
        g.sections
            .iter()
            .any(|s| s.name == "typedefs" && !s.clamped)
    );
}

#[test]
fn encrypted_metadata_reports_entropy() {
    // pseudo-random bytes: no XOR key decodes them, the header reads as high entropy
    let garbage: Vec<u8> = (0..4096u32)
        .map(|i| {
            let mut x = i.wrapping_mul(0x9E37_79B1);
            x ^= x >> 16;
            x = x.wrapping_mul(0x045d_9f3b);
            x ^= x >> 16;
            x as u8
        })
        .collect();
    assert!(entropy(&garbage[..512]) > 6.0);
    let Err(e) = Game::new(&garbage, arm32_dump(), None, false) else {
        panic!("random bytes must not parse");
    };
    assert!(e.contains("entropy"), "{e}");
    assert!(e.contains("encrypted"), "{e}");
}

#[test]
fn dump_json_diagnostics_are_explicit() {
    // with the registration gone, the failures say so instead of reading as missing keys
    let mut so = arm32_dump_pre38();
    so[0x330..0x334].copy_from_slice(&0u32.to_le_bytes());
    let g = Game::new(&build_meta_pre38(24, 2), so, None, true).unwrap();
    assert!(
        g.failures
            .iter()
            .any(|f| f.contains("metadata registration not found"))
    );
    assert!(g.sections.iter().any(|s| s.name == "typedefs"));
}

#[test]
fn aob_formats_filter_and_dedup() {
    // one method whose first bytes are a Thumb `bx lr`: an empty body
    let code = [0x70u8, 0x47, 0x00, 0xbf, 0x70, 0x47, 0x00, 0xbf];
    let g = game_with_code(false, true, &code);
    assert_eq!(g.methods.len(), 1);
    assert!(g.method_empty(&g.methods[0]));
    // the filter: the method's full name contains Player
    assert!(g.aob_sigs(4, Some("player")).len() == 1);
    assert!(g.aob_sigs(4, Some("NoSuchClass")).is_empty());
    // text marks empty + thumb
    let sigs = g.aob_sigs(4, None);
    let text = g.aob_line(&sigs[0]);
    assert!(text.contains("[thumb]"), "{text}");
    assert!(text.contains("[empty]"), "{text}");
    assert!(text.contains("70 47"), "{text}");
    // csv: one row, mode thumb, empty true
    let csv = g.aob_csv(&sigs);
    assert!(csv.starts_with("addr,mode,methods,image,empty,aob"));
    assert!(
        csv.contains("thumb,Game.Player::get_health,\"Assembly-CSharp.dll\",true"),
        "{csv}"
    );
    // the C header: a mask with 0xFF for the bx lr bytes
    let cpp = g.aob_cpp(&sigs);
    assert!(cpp.contains("aob_sig_t AOB[]"), "{cpp}");
    assert!(
        cpp.contains("sig_Game_Player__get_health[] = {0x70,0x47,0x00,0xBF}"),
        "{cpp}"
    );
    assert!(
        cpp.contains("mask_Game_Player__get_health[] = {0xFF,0xFF,0xFF,0xFF}"),
        "{cpp}"
    );
    // the C# table
    let cs = g.aob_cs(&sigs);
    assert!(cs.contains("GAME_PLAYER__GET_HEALTH_Name"), "{cs}");
    assert!(cs.contains("new byte[] {0x70,0x47,0x00,0xBF}"), "{cs}");
    assert!(cs.contains("new bool[] {true,true,true,true}"), "{cs}");
    // dedup: two methods at the same address fold into one row
    let mut so = arm32_dump_pre38();
    // both method table entries and the flat array point at 0x1000
    so[0x214..0x218].copy_from_slice(&0x1001u32.to_le_bytes());
    so[0x1d4..0x1d8].copy_from_slice(&0x1001u32.to_le_bytes());
    let g2 = Game::new(&build_meta_pre38(24, 2), so, None, false).unwrap();
    assert_eq!(g2.methods.len(), 2);
    assert!(g2.methods.iter().all(|m| m.addr == 0x1000));
    let sigs2 = g2.aob_sigs(4, None);
    assert_eq!(sigs2.len(), 1, "identical bodies share one signature");
    assert_eq!(sigs2[0].methods.len(), 2);
}

#[test]
fn method_empty_marks_immediate_returns() {
    // arm64 `ret` first
    let g = game_with_code(true, false, &0xd65f03c0u32.to_le_bytes());
    assert!(g.method_empty(&g.methods[0]));
    // arm64 real code: not empty
    let g = game_with_code(true, false, &0xf9400021u32.to_le_bytes());
    assert!(!g.method_empty(&g.methods[0]));
    // ARM mode `bx lr`
    let g = game_with_code(false, false, &0xe12fff1eu32.to_le_bytes());
    assert!(g.method_empty(&g.methods[0]));
    // all zeros
    let g = game_with_code(false, false, &[0u8; 8]);
    assert!(g.method_empty(&g.methods[0]));
}

#[test]
fn segmented_dumps_merge_and_rebuild_as_elf() {
    // a Frida-style capture: two fragments of an arm32 dump, named START-LENGTH.bin,
    // with a 0x100 gap between them (memory the capture missed)
    let dir = std::env::temp_dir().join(format!("apkscope-segs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let full = arm32_dump_pre38();
    let (a, b) = full.split_at(0x700);
    std::fs::write(dir.join("7a000000000-700.bin"), a).unwrap();
    std::fs::write(
        dir.join(format!("{:x}-{}.bin", 0x7a000000000u64 + 0x800, b.len())),
        b,
    )
    .unwrap();
    // --so <dir>: fragments load, merge (gap zero-filled), analysis sees both halves
    let (base_low, segs) = crate::il2cpp::load_segments(dir.to_str().unwrap()).unwrap();
    assert_eq!(base_low, 0x7a000000000);
    assert_eq!(segs.len(), 2);
    let img = crate::il2cpp::merge_segments(base_low, &segs).unwrap();
    assert_eq!(img.len(), 0x700 + 0x100 + b.len());
    let g = Game::new(&build_meta_pre38(24, 2), img, None, false).unwrap();
    assert_eq!(g.arch, Arch::Arm32);
    assert_eq!(g.methods.len(), 2, "the code fragment carries both methods");
    // --rebuild-so: a loadable ELF with one PT_LOAD per fragment at the captured addresses
    let out = dir.join("rebuilt.so");
    crate::il2cpp::rebuild_elf(g.arch, base_low, &segs, out.to_str().unwrap()).unwrap();
    let elf = std::fs::read(&out).unwrap();
    // the rebuilt ELF parses back through the same section reader, same arch, and the
    // first fragment's data sits at vaddr 0 (the offset from the lowest base)
    let (secs, arch, flat) = sections(&elf).unwrap();
    assert_eq!(arch, Some(Arch::Arm32));
    assert!(!flat);
    let seg0 = secs.iter().find(|s| s.addr == 0 && s.ty == 1).unwrap();
    assert_eq!(seg0.size as usize, 0x700);
    // the bytes survived: the .dll name lands where the flat dump had it
    assert_eq!(
        &elf[seg0.off as usize + 0x100..seg0.off as usize + 0x104],
        b"Asse"
    );
}

#[test]
fn ranges_json_manifest_loads() {
    // a manifest capture: ranges.json pointing at fragment files
    let dir = std::env::temp_dir().join(format!("apkscope-manifest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let so = arm32_dump_pre38();
    std::fs::write(dir.join("chunk0.bin"), &so[..0x700]).unwrap();
    std::fs::write(dir.join("chunk1.bin"), &so[0x700..]).unwrap();
    let manifest = format!(
        r#"[{{"base": "0x1000", "file": "chunk0.bin"}}, {{"base": "0x1800", "size": {}, "file": "chunk1.bin"}}]"#,
        so.len() - 0x700
    );
    std::fs::write(dir.join("ranges.json"), manifest).unwrap();
    let (base_low, segs) =
        crate::il2cpp::load_segments(dir.join("ranges.json").to_str().unwrap()).unwrap();
    assert_eq!(base_low, 0x1000);
    assert_eq!(segs.len(), 2);
    assert_eq!(segs[1].base, 0x1800);
    let img = crate::il2cpp::merge_segments(base_low, &segs).unwrap();
    assert_eq!(img.len(), 0x800 + (so.len() - 0x700));
}

#[test]
fn nested_bundles_and_obb_discovery() {
    use std::io::Write as _;
    let dir = std::env::temp_dir().join(format!("apkscope-il2cpp-nest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let opts = zip::write::SimpleFileOptions::default();
    let meta = build_meta_pre38(24, 2);
    let so = arm32_dump_pre38();

    // a config split inside an asset-pack zip inside an .obb — the lib hides three
    // levels deep, the metadata sits in the plain base
    let mut split = Vec::new();
    {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut split));
        w.start_file("lib/armeabi-v7a/libil2cpp.so", opts).unwrap();
        w.write_all(&so).unwrap();
        w.finish().unwrap();
    }
    let mut pack = Vec::new();
    {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut pack));
        w.start_file("config.armeabi_v7a.apk", opts).unwrap();
        w.write_all(&split).unwrap();
        w.finish().unwrap();
    }
    let obb = dir.join("main.1.com.example.game.obb");
    {
        let mut w = zip::ZipWriter::new(std::fs::File::create(&obb).unwrap());
        w.start_file("assets/asset-pack.zip", opts).unwrap();
        w.write_all(&pack).unwrap();
        w.finish().unwrap();
    }
    let base = dir.join("base.apk");
    {
        let mut w = zip::ZipWriter::new(std::fs::File::create(&base).unwrap());
        w.start_file("assets/bin/Data/Managed/Metadata/global-metadata.dat", opts)
            .unwrap();
        w.write_all(&meta).unwrap();
        w.finish().unwrap();
    }
    // both inputs in one load: the metadata from the base, the armv7 lib from the
    // obb's nested asset-pack split — no --abi hint given
    let g = crate::il2cpp::load(
        &[base.display().to_string(), obb.display().to_string()],
        None,
        false,
    )
    .unwrap();
    assert_eq!(g.arch, Arch::Arm32);
    assert_eq!(g.meta_ver, 24);
    assert_eq!(g.methods.len(), 2, "the deeply-nested lib resolves");
}

#[test]
fn device_abi_is_a_known_abi_or_none() {
    // in a sandbox without adb this is None; on a dev machine with a device it must be
    // one of the Android ABIs apkscope understands
    match crate::il2cpp::device_abi(None) {
        None => {}
        Some(a) => assert!(
            ["arm64-v8a", "armeabi-v7a", "armeabi", "x86_64", "x86"].contains(&a.as_str()),
            "{a}"
        ),
    }
}

#[test]
fn obfuscated_members_are_flagged_by_shape() {
    // the rename pattern itself
    assert!(renamed_name("a"));
    assert!(renamed_name("b7"));
    assert!(renamed_name("cc12"));
    assert!(renamed_name("Z9"));
    assert!(renamed_name("xy"));
    assert!(!renamed_name("health"));
    assert!(!renamed_name("m_CachedPtr"));
    assert!(!renamed_name("aVeryLongName"));
    // a normal class stays unflagged
    let fields = |names: &[&str]| {
        names
            .iter()
            .map(|n| FieldDef {
                name: (*n).into(),
                type_name: "int".into(),
                offset: Some(4),
                token: 1,
                static_: false,
                const_: false,
            })
            .collect::<Vec<_>>()
    };
    assert!(
        obfuscation_reason(
            "Game.Player",
            &fields(&["health", "position", "speed", "hp", "isAlive"])
        )
        .is_none()
    );
    // a renamed class: five short machine-style names out of six
    let reason =
        obfuscation_reason("a.b", &fields(&["a", "b7", "c12", "Z9", "e", "health"])).unwrap();
    assert!(reason.contains("5 of 6"), "{reason}");
    assert!(reason.contains("game-logic"));
    // too few fields: never flagged (Vector3's x/y/z is fine)
    assert!(obfuscation_reason("UnityEngine.Vector3", &fields(&["x", "y", "z"])).is_none());
}
