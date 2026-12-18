//! Method-body scanning: string-literal loads and cross-method calls,
//! arm64 and arm32 (including Thumb).

use super::*;
use std::collections::HashMap;

impl Game {
    pub(crate) fn off(&self, addr: u64) -> Option<usize> {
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
    pub(crate) fn read(&self, addr: u64) -> u64 {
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
