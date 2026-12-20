//! Hermes (React Native) command: which compiled JavaScript bundles the app ships in
//! `assets/` and `res/raw/`, their header facts, and their JavaScript back — in
//! process with the `hermes` feature, through an external `hermes-decomp` binary
//! without it. The measurements behind that split are in
//! docs/experiments/hermes-decomp.md.

use crate::cli::{self, HermesArgs};
use std::io::Read;
#[cfg(not(feature = "hermes"))]
use std::path::PathBuf;

/// One Hermes bundle found in the APK, with its bytes.
struct Bundle {
    name: String,
    bytes: Vec<u8>,
}

/// The HBC version: the low byte of the u32 at offset 8; the rest of the word is flags.
fn version(d: &[u8]) -> u32 {
    u32_at(d, 8) & 0xff
}

/// A little-endian u32 at `o`, 0 past the end. The header layout is the one the
/// string-table reader in src/assets.rs already relies on for every bytecode
/// version React Native ships.
fn u32_at(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4)
        .and_then(|b| b.try_into().ok())
        .map_or(0, u32::from_le_bytes)
}

/// Every Hermes bundle in the APK's assets, detection by the same magic as `search`.
fn find_bundles(apk: &str) -> Result<Vec<Bundle>, String> {
    let f = std::fs::File::open(apk).map_err(|e| format!("{apk}: {e}"))?;
    let mut zip = zip::ZipArchive::new(f).map_err(|e| format!("{apk}: {e}"))?;
    let mut out = Vec::new();
    for i in 0..zip.len() {
        let Ok(mut e) = zip.by_index(i) else {
            continue;
        };
        let name = e.name().map_err(|e| e.to_string())?.into_owned();
        if !crate::assets::is_asset(&name) || name.ends_with('/') {
            continue;
        }
        let mut head = [0u8; 8];
        if e.read_exact(&mut head).is_err() || !crate::assets::is_hermes(&head) {
            continue;
        }
        let mut bytes = Vec::with_capacity(e.size() as usize);
        // `head` holds the magic the reader already consumed
        bytes.extend_from_slice(&head);
        if e.read_to_end(&mut bytes).is_err() {
            continue;
        }
        out.push(Bundle { name, bytes });
    }
    Ok(out)
}

pub fn hermes(a: &HermesArgs) -> Result<(), String> {
    let bundles = find_bundles(&a.apk)?;
    if bundles.is_empty() {
        return Err(format!(
            "{}: no Hermes bundle in assets/ or res/raw/ (not a React Native app \
             compiled with Hermes?)",
            a.apk
        ));
    }
    let names = bundles
        .iter()
        .map(|b| b.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    note!(
        "{} Hermes bundle{}: {names}",
        bundles.len(),
        if bundles.len() == 1 { "" } else { "s" }
    );
    let b = match &a.bundle {
        Some(f) => bundles
            .iter()
            .find(|b| b.name.contains(f.as_str()))
            .ok_or_else(|| format!("--bundle {f}: no such bundle (have: {names})"))?,
        None => &bundles[0],
    };
    note!(
        "{}: HBC v{}, {} functions, {} strings",
        b.name,
        version(&b.bytes),
        u32_at(&b.bytes, 40),
        u32_at(&b.bytes, 52)
    );
    decompile(b, a.function)
}

#[cfg(feature = "hermes")]
fn decompile(b: &Bundle, function: Option<usize>) -> Result<(), String> {
    // the decompiler recurses deeply and uses rayon workers: give both large stacks
    hbc_decomp::configure_thread_pool();
    cli::run_big_stack(|| {
        let mut d = hbc_decomp::Decompiler::new(&b.bytes).map_err(|e| e.to_string())?;
        d.build_closure_context().map_err(|e| e.to_string())?;
        let options = hbc_decomp::DecompileOptionsV2::optimized();
        let js = match function {
            Some(i) => d
                .decompile_function(i, &options)
                .map_err(|e| e.to_string())?,
            None => d.decompile_all(&options).map_err(|e| e.to_string())?,
        };
        cli::emit(&js)
    })
}

#[cfg(not(feature = "hermes"))]
fn decompile(b: &Bundle, function: Option<usize>) -> Result<(), String> {
    let bin = external_decompiler()?;
    let file = b.name.rsplit('/').next().unwrap_or("bundle");
    let hbc =
        std::env::temp_dir().join(format!("apkscope-hermes-{}-{file}.hbc", std::process::id()));
    std::fs::write(&hbc, &b.bytes).map_err(|e| format!("{}: {e}", hbc.display()))?;
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("decompile").arg("--no-cache").arg(&hbc);
    if let Some(i) = function {
        cmd.arg("--function").arg(i.to_string());
    }
    let out = cmd.output().map_err(|e| format!("{}: {e}", bin.display()));
    let _ = std::fs::remove_file(&hbc);
    let _ = std::fs::remove_file(format!("{}.hdcache", hbc.to_string_lossy()));
    let out = out?;
    if !out.status.success() {
        return Err(format!(
            "hermes-decomp: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    cli::emit(&String::from_utf8_lossy(&out.stdout))
}

/// The external decompiler: `HERMES_DECOMP` as a path, else `hermes-decomp` on PATH.
#[cfg(not(feature = "hermes"))]
fn external_decompiler() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("HERMES_DECOMP") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Ok(p);
        }
        return Err("HERMES_DECOMP points to no file".into());
    }
    find_on_path("hermes-decomp").ok_or_else(|| {
        "this build has no `hermes` feature and no hermes-decomp binary on PATH; \
         one: https://github.com/SymbioticSec/hermes-decomp/releases"
            .into()
    })
}

#[cfg(not(feature = "hermes"))]
fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|d| {
        [d.join(name), d.join(format!("{name}.exe"))]
            .into_iter()
            .find(|p| p.is_file())
    })
}

#[cfg(test)]
#[path = "../../tests/apkscope/commands_hermes.rs"]
mod tests;
