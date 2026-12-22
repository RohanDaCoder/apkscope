//! `apkscope patch`: apply an XML patch bundle to an APK, then rebuild and sign.

use apkscope_core::{arsc, dex, rebuild, res, smali};
use std::collections::BTreeMap;

use crate::cli::PatchArgs;
use crate::export;
use crate::patch::{self, Bundle, Op, Patch};
use crate::session;

/// Apply one bundle. Everything is collected before the APK is rewritten, so a bundle that
/// fails anywhere — a class that is not there, a `from` that no method has — changes nothing.
pub fn patch(a: &PatchArgs) -> Result<(), String> {
    let text = std::fs::read_to_string(&a.bundle).map_err(|e| format!("{}: {e}", a.bundle))?;
    let bundle = patch::parse(&text).map_err(|e| format!("{}: {e}", a.bundle))?;
    let chosen = select(&bundle, &a.only, &a.skip)?;
    if a.list {
        return list(&bundle, &chosen);
    }
    let (Some(input), Some(output)) = (&a.input, &a.output) else {
        return Err("give the APK to patch and where to write it (or --list)".into());
    };
    if chosen.is_empty() {
        // like the viewer's Apply: nothing checked, nothing to write, no re-signed
        // APK that only looks patched
        return Err("every patch is skipped: nothing to apply".into());
    }
    let split_bundle = super::build::bundle_output(input, output)?;
    let t = std::time::Instant::now();
    let src = session::prepare(input)?;
    if let Some(target) = &bundle.target {
        check_target(target, &src)?;
    }
    let jar = input.to_lowercase().ends_with(".jar");
    let key = super::build::sign_key(jar, !a.sign.no_sign, &a.sign)?;
    let mut edits = rebuild::Edits::new();
    let mut strings = BTreeMap::new();
    // which patch set which string, for the duplicate error and the refusal's blame
    let mut string_by: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut classes: Option<smali::Classes> = None;
    let mut smali_texts: BTreeMap<String, String> = BTreeMap::new();
    // the op notes are held until the APK is written: a bundle that fails later must
    // not have said that earlier patches applied
    let mut notes: Vec<String> = Vec::new();
    let chosen_len = chosen.len();
    for p in chosen {
        for op in &p.ops {
            match op {
                Op::Return { .. } | Op::Replace { .. } => {
                    let note = format!("{}: {}", p.name, where_(op));
                    let msg = code_op(op, &note, &mut classes, &mut smali_texts, &src)?;
                    notes.push(format!("{note}: {msg}"));
                }
                Op::Str {
                    name,
                    config,
                    value,
                } => {
                    let key = (config.clone().unwrap_or_default(), name.clone());
                    // the second of two ops on one string would silently win; name both
                    if let Some(prev) = string_by.insert(key.clone(), p.name.clone()) {
                        return Err(format!(
                            "string {name:?}{} is set twice, by patch {prev:?} and patch {:?}",
                            config
                                .as_deref()
                                .map(|c| format!(" (config {c:?})"))
                                .unwrap_or_default(),
                            p.name
                        ));
                    }
                    strings.insert(key, value.clone());
                }
            }
        }
    }
    if let Some(classes) = &mut classes {
        for (class, text) in &smali_texts {
            classes
                .set_text(text)
                .map_err(|e| format!("{class}: {e}"))?;
        }
        let changed = classes.write(&mut edits)?;
        notes.push(format!(
            "assembled {} edited class(es) into {}",
            smali_texts.len(),
            changed.join(", ")
        ));
    }
    if !strings.is_empty() {
        let table = export::open(&src)?
            .read("resources.arsc")
            .ok_or("no resources.arsc: <string> edits need one")?;
        let set = arsc::set_strings(&table, &strings)
            .map_err(|e| string_refusal(e, &table, &strings, &string_by))?;
        edits.insert("resources.arsc".into(), Some(set));
    }
    let (size, apks, checks) =
        super::build::write(input, &src, &edits, output, key.as_ref(), split_bundle)?;
    for n in &notes {
        crate::note!("{n}");
    }
    crate::note!(
        "wrote {output} ({} bytes, {}{} edits, {} of {} patch(es)) in {:.1}s",
        size,
        if split_bundle {
            format!("{apks} APKs, ")
        } else {
            String::new()
        },
        edits.len(),
        chosen_len,
        bundle.patches.len(),
        t.elapsed().as_secs_f64()
    );
    if let Some(k) = &key {
        for l in checks {
            crate::note!("{l}");
        }
        if let Some(c) = apkscope_core::sign::parse_cert(&k.cert) {
            crate::note!("signer: {}  (SHA-256 {})", c.subject, c.sha256);
        }
    }
    Ok(())
}

/// A failed `<string>` edit, naming the patch that asked for it: the whole-batch error
/// names only the resource, and a refusal should say whose string the table refused.
/// Only the error path pays for the one-at-a-time retry.
fn string_refusal(
    batch: apkscope_core::Error,
    table: &[u8],
    strings: &BTreeMap<(String, String), String>,
    by: &BTreeMap<(String, String), String>,
) -> String {
    for (key, value) in strings {
        let one = std::iter::once((key.clone(), value.clone())).collect();
        if let Err(e) = arsc::set_strings(table, &one) {
            return match by.get(key) {
                Some(p) => format!("patch {p:?}: {e}"),
                None => e.to_string(),
            };
        }
    }
    // not one string's refusal — a broken table, say: the batch error as it is
    batch.to_string()
}

/// One code op — `<return>` or `<replace>` — applied to the class's smali text.
fn code_op(
    op: &Op,
    note: &str,
    classes: &mut Option<smali::Classes>,
    smali: &mut BTreeMap<String, String>,
    src: &str,
) -> Result<String, String> {
    let (class, method, sig) = match op {
        Op::Return {
            class, method, sig, ..
        }
        | Op::Replace {
            class, method, sig, ..
        } => (class, method, sig),
        Op::Str { .. } => return Err(format!("{note}: not a code op")),
    };
    let at = patch::At {
        class: class.clone(),
        method: method.clone(),
        sig: sig.clone(),
        note: note.to_string(),
    };
    let text = class_text(classes, smali, class, src).map_err(|e| format!("{note}: {e}"))?;
    let mut trial = text.clone();
    let msg = match op {
        Op::Return { value, .. } => {
            let n = patch::returns(&mut trial, &at, value.as_deref())?;
            format!("{n} method(s) stubbed")
        }
        Op::Replace { from, to, once, .. } => {
            let n = patch::replaces(&mut trial, &at, from, to, *once)?;
            format!("{n} line(s) changed")
        }
        Op::Str { .. } => unreachable!("the match above took the only ops that reach here"),
    };
    *text = trial;
    Ok(msg)
}

/// The `<target>` against the APK's own manifest: the one place a bundle says what it is for.
fn check_target(target: &patch::Target, src: &str) -> Result<(), String> {
    let data = crate::quick::read_entry(src, "AndroidManifest.xml")
        .ok()
        .flatten()
        .ok_or("no AndroidManifest.xml: the bundle's <target> cannot be checked")?;
    let text = res::decode_xml(&data, None)?;
    let (package, name, code) = patch::manifest_id(&text);
    target.matches(package.as_deref(), name.as_deref(), code)
}

/// The patches to apply: `--only` names them, `--skip` drops them; both name real patches, so
/// a typo cannot quietly deselect half a bundle.
fn select<'a>(
    bundle: &'a Bundle,
    only: &[String],
    skip: &[String],
) -> Result<Vec<&'a Patch>, String> {
    let known = |names: &[String], what: &str| {
        names.iter().try_for_each(|n| {
            bundle
                .patches
                .iter()
                .any(|p| &p.name == n)
                .then_some(())
                .ok_or_else(|| format!("no patch named {n:?} to {what}"))
        })
    };
    known(only, "apply")?;
    known(skip, "skip")?;
    Ok(bundle
        .patches
        .iter()
        .filter(|p| only.is_empty() || only.contains(&p.name))
        .filter(|p| !skip.contains(&p.name))
        .collect())
}

/// `--list`: the bundle, its target and its patches, with the chosen ones marked.
fn list(bundle: &Bundle, chosen: &[&Patch]) -> Result<(), String> {
    let mut out = String::new();
    let meta = [
        bundle.name.as_deref().map(|v| format!("name: {v}")),
        bundle.author.as_deref().map(|v| format!("author: {v}")),
        bundle.version.as_deref().map(|v| format!("version: {v}")),
        bundle.description.as_deref().map(str::to_string),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(", ");
    if !meta.is_empty() {
        out.push_str(&meta);
        out.push_str("\n\n");
    }
    if let Some(t) = &bundle.target {
        let mut line = format!("target: package {}", t.package);
        if let Some(v) = &t.version_name {
            line.push_str(&format!(", versionName {v}"));
        }
        for (v, cmp) in [(t.min_version_code, ">="), (t.max_version_code, "<=")] {
            if let Some(v) = v {
                line.push_str(&format!(", versionCode {cmp} {v}"));
            }
        }
        out.push_str(&line);
        out.push('\n');
    }
    for p in &bundle.patches {
        out.push_str(&format!(
            "{}{} ({} op(s))",
            match chosen.iter().any(|c| c.name == p.name) {
                true => "[x] ",
                false => "[ ] ",
            },
            p.name,
            p.ops.len()
        ));
        if let Some(d) = &p.description {
            out.push_str(&format!(" - {d}"));
        }
        out.push('\n');
    }
    crate::cli::emit(&out)
}

/// How an op is named in notes and errors.
fn where_(op: &Op) -> String {
    match op {
        Op::Return {
            class,
            method,
            line,
            ..
        } => {
            format!("<return {class}#{method}> (line {line})")
        }
        Op::Replace {
            class,
            method,
            line,
            ..
        } => {
            format!("<replace {class}#{method}> (line {line})")
        }
        Op::Str { name, .. } => format!("<string {name}>"),
    }
}

/// The class's smali as edited so far: printed from the DEX once, then kept for the next op on
/// the same class. The DEX files only open for editing when a bundle edits code.
fn class_text<'a>(
    classes: &mut Option<smali::Classes>,
    smali: &'a mut BTreeMap<String, String>,
    class: &str,
    src: &str,
) -> Result<&'a mut String, String> {
    // `a.b.C`, `a/b/C` and `La/b/C;` are the same class: the cache is keyed by the descriptor
    // so two ops that spell the class differently edit one text, instead of printing two and
    // letting the second set_text quietly drop the first's edits
    match smali.entry(dex::descriptor(class)) {
        std::collections::btree_map::Entry::Occupied(e) => Ok(e.into_mut()),
        std::collections::btree_map::Entry::Vacant(e) => {
            let print = |c: &mut smali::Classes| {
                let (doc, model) = c.class(class)?;
                Ok::<String, apkscope_core::Error>(smali::text::print(doc.source(), &model))
            };
            let text = match classes {
                Some(c) => print(c)?,
                None => {
                    let mut c = smali::Classes::new(export::open(src)?.dex()?);
                    let text = print(&mut c)?;
                    *classes = Some(c);
                    text
                }
            };
            Ok(e.insert(text))
        }
    }
}

#[cfg(test)]
#[path = "../../tests/apkscope/commands_patch.rs"]
mod tests;
