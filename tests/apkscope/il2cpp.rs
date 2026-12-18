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
    assert_eq!(
        unity_from_meta(31),
        Some("2022.3.16+ / 2023.x / 6000.0-6000.2")
    );
    assert!(unity_from_meta(38).unwrap().contains("Unity 6"));
    assert_eq!(unity_from_meta(30), None);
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
    md[4..8].copy_from_slice(&27u32.to_le_bytes());
    let Err(e) = Game::new(&md, arm32_dump(), None, false) else {
        panic!("v27 must be rejected")
    };
    assert!(e.contains("v27"), "{e}");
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
