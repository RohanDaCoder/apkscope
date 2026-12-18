use super::*;

fn doc(json: &str) -> serde_json::Value {
    serde_json::from_str(json).unwrap()
}

const OLD: &str = r#"{
  "schema": {"name": "apkscope.il2cpp.dump", "version": 1},
  "metadata_version": 24, "metadata_version_detail": "24.2",
  "arch": "armeabi-v7a", "literals": ["hello"],
  "classes": [
    {"name": "Game.Player", "size": 32, "fields": [
      {"name": "health", "type": "int", "offset": 24},
      {"name": "position", "type": "int[]", "offset": 28},
      {"name": "counter", "type": "int", "offset": null}
    ]},
    {"name": "Game.Old", "size": 8, "fields": []}
  ],
  "methods": [
    {"method": "Game.Player::get_health", "addr": "0x1000"},
    {"method": "Game.Old::run", "addr": "0x2000"}
  ]
}"#;

const NEW: &str = r#"{
  "schema": {"name": "apkscope.il2cpp.dump", "version": 1},
  "metadata_version": 24, "metadata_version_detail": "24.2",
  "arch": "armeabi-v7a", "literals": ["hello"],
  "classes": [
    {"name": "Game.Player", "size": 36, "fields": [
      {"name": "health", "type": "long", "offset": 32},
      {"name": "position", "type": "int[]", "offset": 28},
      {"name": "mana", "type": "int", "offset": 40}
    ]},
    {"name": "Game.New", "size": 8, "fields": []}
  ],
  "methods": [
    {"method": "Game.Player::get_health", "addr": "0x1040"},
    {"method": "Game.New::start", "addr": "0x3000"}
  ]
}"#;

#[test]
fn diff_reports_moves_renames_and_relocations() {
    let (lines, j) = diff_docs(&doc(OLD), &doc(NEW));
    let text = lines.join("\n");
    assert!(text.contains("## classes: +1 -1"), "{text}");
    assert!(text.contains("+ Game.New"), "{text}");
    assert!(text.contains("- Game.Old"), "{text}");
    assert!(text.contains("+ Game.Player#mana"), "{text}");
    assert!(text.contains("~ Game.Player#health: int -> long"), "{text}");
    assert!(
        text.contains("~ Game.Player#health: offset 0x18 -> 0x20"),
        "{text}"
    );
    assert!(text.contains("+ Game.New::start"), "{text}");
    assert!(
        text.contains("~ Game.Player::get_health: 0x1000 -> 0x1040"),
        "{text}"
    );
    assert!(text.contains("~ Game.Player: size 32 -> 36"), "{text}");
    assert_eq!(j["classes"]["added"].as_array().unwrap().len(), 1);
    assert_eq!(j["moved_offsets"].as_array().unwrap().len(), 1);
    assert_eq!(j["methods"]["relocated"].as_array().unwrap().len(), 1);
}

#[test]
fn diff_of_identical_dumps_is_empty() {
    let (lines, j) = diff_docs(&doc(OLD), &doc(OLD));
    assert!(
        lines
            .iter()
            .all(|l| l.starts_with("##") && (l.ends_with(": +0 -0") || l.ends_with(": 0"))),
        "{lines:?}"
    );
    assert!(lines.iter().all(|l| l.starts_with("##")), "{lines:?}");
    assert_eq!(j["classes"]["added"].as_array().unwrap().len(), 0);
    assert_eq!(j["moved_offsets"].as_array().unwrap().len(), 0);
}

#[test]
fn cached_dump_rehydrates() {
    // the cache path is content-addressed: same inputs (and abi) hit the same file,
    // a different abi or contents do not
    let (meta, so) = (b"metadata-bytes", b"so-bytes");
    assert_eq!(
        crate::il2cpp::dump_cache_path(meta, so, None),
        crate::il2cpp::dump_cache_path(meta, so, None)
    );
    assert_ne!(
        crate::il2cpp::dump_cache_path(meta, so, None),
        crate::il2cpp::dump_cache_path(meta, so, Some("armeabi-v7a"))
    );
    assert_ne!(
        crate::il2cpp::dump_cache_path(meta, so, None),
        crate::il2cpp::dump_cache_path(b"other", so, None)
    );
    let back = crate::il2cpp::Game::from_cache(&doc(OLD)).unwrap();
    assert!(back.cached);
    assert_eq!(back.meta_ver, 24);
    assert_eq!(back.meta_detail, "24.2");
    assert_eq!(back.arch, crate::il2cpp::Arch::Arm32);
    assert_eq!(back.literals, vec!["hello"]);
    assert_eq!(back.methods.len(), 2);
    assert_eq!(back.methods[0].name, "Game.Player::get_health");
    assert_eq!(back.methods[0].addr, 0x1000);
    let player = back
        .classes
        .iter()
        .find(|c| c.name == "Game.Player")
        .unwrap();
    assert_eq!(player.size, Some(32));
    assert_eq!(player.fields[0].name, "health");
    assert_eq!(player.fields[0].offset, Some(24));
    // the rehydrated game emits the same document again (minus optional keys it never had)
    let redump = back.dump_doc();
    assert_eq!(redump["classes"].as_array().unwrap().len(), 2);
    assert_eq!(redump["methods"].as_array().unwrap().len(), 2);
}
