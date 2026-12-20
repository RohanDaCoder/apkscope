//! `hermes` header facts against the layout src/assets.rs already reads: the first
//! 56 bytes of a bundle the real compiler chain produced (hermesc 0.13, HBC v96).

use super::{u32_at, version};

/// The header of a real Hermes bundle: magic, version 96, 12 functions, 41 strings.
const HEAD: [u8; 56] = [
    0xC6, 0x1F, 0xBC, 0x03, // magic: C6 1F BC 03 C1 03 19 1F
    0xC1, 0x03, 0x19, 0x1F, //
    0x60, 0x00, 0x00, 0x00, // version 96
    0x7B, 0xA6, 0x41, 0x91, // source hash
    0xBF, 0x58, 0x0B, 0x16, //
    0x38, 0x36, 0x1B, 0x5A, //
    0xB6, 0xFC, 0xEE, 0x94, //
    0x76, 0x6D, 0x3D, 0x04, // reserved bitfield
    0x2A, 0x0A, 0x00, 0x00, // fileLength 2602
    0x00, 0x00, 0x00, 0x00, // globalCodeIndex
    0x0C, 0x00, 0x00, 0x00, // functionCount 12
    0x02, 0x00, 0x00, 0x00, // stringKindCount 2
    0x15, 0x00, 0x00, 0x00, // identifierCount 21
    0x29, 0x00, 0x00, 0x00, // stringCount 41
];

#[test]
fn reads_the_header_fields_of_a_real_bundle() {
    assert!(crate::assets::is_hermes(&HEAD));
    assert_eq!(version(&HEAD), 96);
    assert_eq!(u32_at(&HEAD, 32), 2602); // fileLength
    assert_eq!(u32_at(&HEAD, 40), 12); // functionCount
    assert_eq!(u32_at(&HEAD, 52), 41); // stringCount
}

#[test]
fn version_masks_the_flags_in_the_same_word() {
    // the version word's high bits are flags; only the low byte is the version
    let mut d = HEAD;
    d[8] = 0x60;
    d[9] = 0x00;
    d[10] = 0x00;
    d[11] = 0x04;
    assert_eq!(version(&d), 96);
}
