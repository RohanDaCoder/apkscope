//! AOB signatures: pattern bytes plus mask bytes per instruction encoding,
//! exported as text, JSON, CSV, C and C#.

use super::*;
use std::collections::HashMap;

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

pub(crate) fn mask_word(mask: &mut [bool], byte: usize, wm: u32) {
    for b in 0..4 {
        if byte + b < mask.len() {
            // a byte is wildcarded when any of its bits is masked
            mask[byte + b] |= (wm >> (8 * b)) & 0xff != 0;
        }
    }
}

pub(crate) fn mask_hw(mask: &mut [bool], hw: usize, m: u16) {
    for b in 0..2 {
        if hw * 2 + b < mask.len() {
            mask[hw * 2 + b] |= (m >> (8 * b)) & 0xff != 0;
        }
    }
}

/// arm64: wildcard the immediate of every instruction class that encodes one; registers
/// and opcodes stay literal.
pub(crate) fn arm64_imm_mask(x: u32) -> u32 {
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
pub(crate) fn arm_imm_mask(x: u32) -> u32 {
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
pub(crate) fn thumb_mask32(a: u16, b: u16) -> (u16, u16) {
    if a & 0xfbf0 == 0xf240 || a & 0xfbf0 == 0xf2c0 {
        (0x040f, 0x700f) // MOVW/MOVT: i+imm4, imm3+imm8
    } else if a & 0xf800 == 0xf000 && b & 0xd000 == 0xd000 {
        (0x07ff, 0x2fff) // BL/BLX pair: S+imm10, J1+J2+imm11
    } else {
        (0, 0)
    }
}

pub(crate) fn thumb_mask16(x: u16) -> u16 {
    if x & 0xf800 == 0x4800 {
        0x00ff // LDR literal imm8
    } else {
        0
    }
}
