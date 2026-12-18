//! The parsed-dump cache: a versioned JSON document that skips re-parsing
//! on the next dump of the same inputs.

use super::*;
use std::collections::HashMap;

/// The parsed-dump cache path for one metadata+lib pair: keyed by the FNV-1a hash of
/// both files' contents, the ABI and the apkscope version. --dump results live here so
/// repeated --field / --method-listing / --literals queries skip the parse and the
/// signature scans.
pub fn dump_cache_path(meta: &[u8], so: &[u8], abi: Option<&str>) -> std::path::PathBuf {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for part in [
        meta,
        so,
        abi.unwrap_or("").as_bytes(),
        env!("CARGO_PKG_VERSION").as_bytes(),
    ] {
        for &b in part {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    }
    crate::cache::root()
        .join("il2cpp")
        .join(format!("{h:016x}.json"))
}

/// Serve a --dump from the cache when the pair was parsed before: same metadata + lib
/// contents (and ABI and apkscope version). `abi` is part of the key because a different
/// split's lib resolves different addresses.
pub fn cache_read(meta: &[u8], so: &[u8], abi: Option<&str>) -> Option<Game> {
    let path = dump_cache_path(meta, so, abi);
    let text = std::fs::read_to_string(path).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&text).ok()?;
    Game::from_cache(&doc).ok()
}

/// Write a --dump result to the cache (atomically: a temp file, then rename).
pub fn cache_write(g: &Game, meta: &[u8], so: &[u8], abi: Option<&str>) {
    let path = dump_cache_path(meta, so, abi);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    let doc = g.dump_doc();
    if std::fs::write(&tmp, format!("{doc}\n")).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
        crate::note!("cached the parsed dump for next time (--no-cache skips reading it)");
    }
}

impl Game {
    /// Rehydrate a cached dump document (dump_doc's shape, via the on-disk cache) into a
    /// Game: classes, methods, literals and diagnostics — enough to serve --dump,
    /// --field, --type, --literals and the method listing without re-parsing anything.
    /// Queries that need the code bypass the cache.
    pub fn from_cache(doc: &serde_json::Value) -> Result<Game, String> {
        let str = |v: &serde_json::Value, k: &str| v[k].as_str().map(str::to_string);
        let arch = match str(doc, "arch").as_deref() {
            Some("arm64-v8a") => Arch::Arm64,
            Some("armeabi-v7a") => Arch::Arm32,
            _ => return Err("cache: no arch".into()),
        };
        let methods = doc["methods"]
            .as_array()
            .ok_or("cache: no methods")?
            .iter()
            .map(|m| Method {
                addr: m["addr"]
                    .as_str()
                    .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                    .unwrap_or(0),
                image: m["image"].as_str().unwrap_or_default().to_string(),
                name: m["method"].as_str().unwrap_or_default().to_string(),
                thumb: m["thumb"].as_bool().unwrap_or(false),
            })
            .collect();
        let classes = doc["classes"]
            .as_array()
            .ok_or("cache: no classes")?
            .iter()
            .map(|c| ClassDef {
                image: c["image"].as_str().unwrap_or_default().to_string(),
                name: c["name"].as_str().unwrap_or_default().to_string(),
                index: c["type_def_index"].as_u64().unwrap_or_default() as u32,
                token: c["token"].as_u64().unwrap_or_default() as u32,
                valuetype: c["valuetype"].as_bool().unwrap_or(false),
                enum_type: str(c, "enum_type"),
                parent: str(c, "parent"),
                size: c["size"].as_i64(),
                size_computed: c["size_computed"].as_bool().unwrap_or(false),
                offsets: match c["offsets"].as_str() {
                    Some("binary") => "binary",
                    Some("computed") => "computed",
                    _ => "",
                },
                obfuscated: str(c, "obfuscated"),
                fields: c["fields"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|f| FieldDef {
                                name: f["name"].as_str().unwrap_or_default().to_string(),
                                type_name: f["type"].as_str().unwrap_or_default().to_string(),
                                offset: f["offset"].as_i64(),
                                token: f["token"].as_u64().unwrap_or_default() as u32,
                                static_: f["static"].as_bool().unwrap_or(false),
                                const_: f["const"].as_bool().unwrap_or(false),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            })
            .collect();
        let sections = doc["sections"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|x| SectionInfo {
                        name: x["name"].as_str().unwrap_or_default().to_string(),
                        offset: x["offset"].as_u64().unwrap_or_default() as usize,
                        size: x["size"].as_u64().unwrap_or_default() as usize,
                        count: x["count"].as_u64().unwrap_or_default() as usize,
                        clamped: x["state"].as_str() == Some("clamped"),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut game = Game {
            so: Vec::new(),
            secs: Vec::new(),
            arch,
            flat: doc["flat_dump"].as_bool().unwrap_or(false),
            abi: str(doc, "abi"),
            rel: HashMap::new(),
            methods,
            literals: doc["literals"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            meta_ver: doc["metadata_version"].as_u64().unwrap_or_default() as u32,
            meta_detail: str(doc, "metadata_version_detail").unwrap_or_default(),
            unity: doc["unity"].as_str().map(|u| {
                (
                    u.to_string(),
                    doc["unity_estimated"].as_bool().unwrap_or(false),
                )
            }),
            protected: str(doc, "protected"),
            regs: None,
            classes,
            usages: HashMap::new(),
            types: None,
            salvage: doc["salvage"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            sections,
            failures: doc["failures"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            cached: true,
        };
        // registrations are display-only in a cached game (no binary to read)
        if let Some(r) = doc["registrations"]["metadata"].as_str() {
            let addr = u64::from_str_radix(r.trim_start_matches("0x"), 16).unwrap_or(0);
            game.regs = Some(Regs {
                addr,
                code_gen_modules: doc["registrations"]["code_gen_modules"]
                    .as_str()
                    .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                    .unwrap_or(0),
                metadata_usages: 0,
                types: 0,
                num_types: 0,
                field_offsets: 0,
                sizes: 0,
            });
        }
        Ok(game)
    }
}
