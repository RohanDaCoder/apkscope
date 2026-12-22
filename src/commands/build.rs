//! `apkscope build`: apply edits, zipalign, sign v2 + v3, then verify the result.

use apkscope_core::{apksign, arsc, axml, rebuild, res, resources, smali, table};

use crate::cli::BuildArgs;
use crate::export;
use crate::session;

/// A password from `pass:TEXT`, `env:VAR` or `file:PATH` (first line), else the text itself
/// (the forms apksigner takes). `env:` / `file:` keep it out of shell history and process lists.
fn password(spec: &str) -> Result<String, String> {
    if let Some(t) = spec.strip_prefix("pass:") {
        Ok(t.to_string())
    } else if let Some(v) = spec.strip_prefix("env:") {
        std::env::var(v).map_err(|_| format!("environment variable {v} is not set"))
    } else if let Some(f) = spec.strip_prefix("file:") {
        let t = std::fs::read_to_string(f).map_err(|e| format!("{f}: {e}"))?;
        Ok(t.lines().next().unwrap_or("").to_string())
    } else {
        Ok(spec.to_string())
    }
}

/// The key `build` and `patch` sign with: one from a keystore, a .pk8 key with its
/// certificate, or apkscope's own key when neither is given. `None` for `--no-sign`; a .jar
/// is never signed, Android does not verify one.
pub(super) fn sign_key(
    jar: bool,
    sign: bool,
    a: &crate::cli::SignArgs,
) -> Result<Option<apksign::Key>, String> {
    let (key, cert, ks) = (a.key.as_deref(), a.cert.as_deref(), a.ks.as_deref());
    if (jar || !sign) && (key.is_some() || cert.is_some() || ks.is_some()) {
        return Err("--key/--cert/--ks sign an APK: not a .jar, and not with --no-sign".into());
    }
    if ks.is_some() && (key.is_some() || cert.is_some()) {
        return Err("use either --ks or --key/--cert".into());
    }
    if ks.is_none() && (a.ks_pass.is_some() || a.ks_key_pass.is_some() || a.ks_alias.is_some()) {
        return Err("--ks-pass, --ks-key-pass and --ks-alias go with --ks".into());
    }
    Ok(match (key, cert) {
        _ if jar || !sign => None,
        _ if ks.is_some() => Some(apksign::load_keystore(
            std::path::Path::new(ks.unwrap_or_default()),
            &password(a.ks_pass.as_deref().ok_or("--ks needs --ks-pass")?)?,
            a.ks_key_pass
                .as_deref()
                .map(password)
                .transpose()?
                .as_deref(),
            a.ks_alias.as_deref(),
        )?),
        (Some(k), Some(c)) => Some(apksign::load(
            std::path::Path::new(k),
            std::path::Path::new(c),
        )?),
        (None, None) => {
            let (k, dir) = apksign::default_key()?;
            crate::note!("signing with apkscope's key in {}", dir.display());
            Some(k)
        }
        _ => return Err("--key and --cert go together".into()),
    })
}

/// `--no-sign` leaves the APK unsigned; a JAR never is signed, Android does not verify one.
pub fn build(a: &BuildArgs) -> Result<(), String> {
    let input = a.input.as_str();
    let output = a.output.as_str();
    let mut edits = rebuild::Edits::new();
    for v in &a.put {
        let (name, file) = v.split_once('=').ok_or("--put needs name=file")?;
        edits.insert(
            name.to_string(),
            Some(std::fs::read(file).map_err(|e| format!("{file}: {e}"))?),
        );
    }
    for name in &a.delete {
        edits.insert(name.clone(), None);
    }
    let sign = !a.sign.no_sign;
    let mut strings = std::collections::BTreeMap::new();
    for v in &a.string {
        let (k, text) = v.split_once('=').ok_or("--string needs name=value")?;
        let (name, config) = k.split_once('@').unwrap_or((k, ""));
        strings.insert((config.to_string(), name.to_string()), text.to_string());
    }
    let res_dir = a.res.clone();
    let manifest = a.manifest.clone();
    let jar = input.to_lowercase().ends_with(".jar");
    let bundle = bundle_output(input, output)?;
    let key = sign_key(jar, sign, &a.sign)?;
    let t = std::time::Instant::now();
    let src = session::prepare(input)?;
    if res_dir.is_some() && (manifest.is_some() || !strings.is_empty()) {
        return Err(
            "--res has the manifest and the strings: not with --manifest or --string".into(),
        );
    }
    if let Some(dir) = &res_dir {
        // everything `apkscope res` wrote: a values file that is gone has no values
        // the APK's own manifest, decoded: what an apktool folder's `apktool.yml` does
        // not carry falls back to it (#98)
        let own = crate::quick::read_entry(&src, "AndroidManifest.xml")
            .ok()
            .flatten()
            .and_then(|d| res::decode_xml(&d, None).ok());
        let (files, complete, kind) =
            foreign_tree(crate::read_tree(std::path::Path::new(dir))?, own.as_deref());
        if let Some(kind) = kind {
            crate::note!(
                "{dir}: {kind} layout; changed and new files are applied, files missing from it are kept"
            );
        }
        let mut apk = export::open(&src)?;
        let changed = resources::edits(&mut apk, &files, complete)?;
        crate::note!("{} resource file(s) changed", changed.len());
        edits.extend(changed);
    }
    if let Some(m) = &manifest {
        // text manifest -> binary XML, typed like the original
        let text = std::fs::read_to_string(m).map_err(|e| format!("{m}: {e}"))?;
        let mut a = export::open(&src)?;
        let table = a.read("resources.arsc").and_then(|d| table::read(&d).ok());
        let names = table
            .as_ref()
            .map(res::Names::new)
            .ok_or("no resources.arsc to resolve @references")?;
        let bin = axml::encode(&text, a.read("AndroidManifest.xml").as_deref(), &names)
            .map_err(|e| format!("{m}: {e}"))?;
        edits.insert("AndroidManifest.xml".into(), Some(bin));
    }
    if !strings.is_empty() {
        let table = export::open(&src)?
            .read("resources.arsc")
            .ok_or("no resources.arsc")?;
        edits.insert(
            "resources.arsc".into(),
            Some(arsc::set_strings(&table, &strings)?),
        );
    }
    let smali_srcs = match a.smali.is_empty() {
        true => Vec::new(),
        false => super::edit::smali_sources(&src, &a.smali)?,
    };
    if !smali_srcs.is_empty() {
        let changed = smali::inject(&src, &smali_srcs, &mut edits)?;
        crate::note!(
            "assembled {} smali class(es) into {}",
            smali_srcs.len(),
            changed.join(", ")
        );
    }
    let (size, apks, checks) = write(input, &src, &edits, output, key.as_ref(), bundle)?;
    crate::note!(
        "wrote {output} ({size} bytes, {}{} edits) in {:.1}s",
        if bundle {
            format!("{apks} APKs, ")
        } else {
            String::new()
        },
        edits.len(),
        t.elapsed().as_secs_f64()
    );
    for l in checks {
        crate::note!("{l}");
    }
    if let Some(k) = &key {
        if let Some(c) = apkscope_core::sign::parse_cert(&k.cert) {
            crate::note!("signer: {}  (SHA-256 {})", c.subject, c.sha256);
        }
        match export::min_sdk(&src, &edits) {
            Some(m) if m >= 24 => crate::note!("signed v2 + v3 (minSdkVersion {m}: no v1 needed)"),
            m => crate::note!(
                "signed v1 + v2 + v3 (minSdkVersion {}: Android 5-6 check the v1 JAR signature)",
                m.map_or("unset".into(), |m| m.to_string())
            ),
        }
    }
    Ok(())
}

/// Whether `input` is a bundle of APKs, which is written back as one: an `.apk` output would
/// silently drop every split, so that name is refused. Shared by `build` and `patch`.
pub(super) fn bundle_output(input: &str, output: &str) -> Result<bool, String> {
    let is = |p: &str| {
        std::path::Path::new(p)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .is_some_and(|e| matches!(e.as_str(), "apks" | "xapk" | "apkm"))
    };
    if is(input) && !is(output) {
        return Err(format!(
            "{input} is a bundle of APKs: name the output .xapk, .apkm or .apks so its splits are kept"
        ));
    }
    Ok(is(input))
}

/// Write the edited APK, or the whole bundle around it (`src` is its base split). Returns the
/// size, the number of APKs written and the signature check's lines.
pub(super) fn write(
    input: &str,
    src: &str,
    edits: &rebuild::Edits,
    output: &str,
    key: Option<&apksign::Key>,
    bundle: bool,
) -> Result<(u64, usize, Vec<String>), String> {
    let out = std::path::Path::new(output);
    if bundle {
        return export::write_bundle(input, src, edits, out, key);
    }
    let size = export::write_apk(src, edits, out, key)?;
    let checks = match key {
        Some(_) => apksign::verify(output)?,
        None => Vec::new(),
    };
    Ok((size, 1, checks))
}

type Tree = std::collections::BTreeMap<String, Vec<u8>>;

/// A resource folder from another tool, mapped onto the layout `apkscope res` writes
/// (`AndroidManifest.xml`, `res/...`): apktool (`apktool.yml` + `res/`) or APKEditor
/// (`resources/package_1/res/`). Returns (files, complete, the tool's name). Another tool's
/// folder is never taken as complete, so a file it leaves out is not removed from the APK;
/// its `public.xml` (an id listing, not an edit) is ignored.
/// `own` is the decoded manifest of the APK being built, for the apktool case below.
fn foreign_tree(mut files: Tree, own: Option<&str>) -> (Tree, bool, Option<&'static str>) {
    let keep = |k: &str| {
        k == "AndroidManifest.xml" || (k.starts_with("res/") && k != "res/values/public.xml")
    };
    if let Some(yml) = files.remove("apktool.yml") {
        // apktool keeps the version and the SDK levels out of the manifest it writes,
        // in `apktool.yml`, and passes them to aapt2 on build. Put them back on the
        // folder's text manifest — what the yml says, and the APK's own for a key the
        // yml does not carry (older apktool writes fewer) — or a `--res` build would
        // drop them: versionCode 1, any SDK, not the same app (#98)
        let mut out: Tree = files.into_iter().filter(|(k, _)| keep(k)).collect();
        if let Some(manifest) = out.get_mut("AndroidManifest.xml")
            && let Ok(text) = std::str::from_utf8(manifest)
        {
            let patched = yml_on_manifest(text, &String::from_utf8_lossy(&yml), own);
            *manifest = patched.into_bytes();
        }
        return (out, false, Some("apktool"));
    }
    const EDITOR: &str = "resources/package_1/";
    if files.keys().any(|k| k.starts_with(EDITOR)) {
        let out = files
            .into_iter()
            .filter_map(|(k, v)| {
                let k = k.strip_prefix(EDITOR).map(str::to_string).unwrap_or(k);
                keep(&k).then_some((k, v))
            })
            .collect();
        return (out, false, Some("APKEditor"));
    }
    (files, true, None)
}

/// The `versionInfo` and `sdkInfo` of an `apktool.yml`, as apktool writes them: flat
/// `key: 'value'` lines under the two headings. `None` for a key the file does not
/// carry. No YAML reader — the headings' flat lines are all of the format this needs.
fn yml_versions(
    yml: &str,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    // (versionCode, versionName, minSdkVersion, targetSdkVersion)
    let mut section = "";
    let mut out = (None, None, None, None);
    for l in yml.lines() {
        let t = l.trim_end();
        if !l.starts_with([' ', '\t']) && t.ends_with(':') {
            section = &t[..t.len() - 1];
            continue;
        }
        let Some((k, v)) = l.split_once(':') else {
            continue;
        };
        let v = yml_scalar(v);
        let set = |slot: &mut Option<String>| *slot = v.clone();
        match (section, k.trim()) {
            ("versionInfo", "versionCode") => set(&mut out.0),
            ("versionInfo", "versionName") => set(&mut out.1),
            ("sdkInfo", "minSdkVersion") => set(&mut out.2),
            ("sdkInfo", "targetSdkVersion") => set(&mut out.3),
            _ => {}
        }
    }
    out
}

/// A yml scalar as text for an XML attribute: its quotes off (`''` in a single-quoted one is
/// a quote), escaped for the manifest it goes into. `None` for nothing and for a plain
/// `null`, which is how apktool writes the version name of an app that has none.
fn yml_scalar(v: &str) -> Option<String> {
    let v = v.trim();
    let inside = |q: char| v.strip_prefix(q).and_then(|v| v.strip_suffix(q));
    let v = if let Some(v) = inside('\'') {
        v.replace("''", "'")
    } else if let Some(v) = inside('"') {
        v.replace("\\\"", "\"").replace("\\\\", "\\")
    } else if v == "null" || v == "~" {
        return None;
    } else {
        v.to_string()
    };
    (!v.is_empty()).then(|| res::xml_escape(&v))
}

/// A decoded manifest's own version and SDK levels, for the keys an `apktool.yml` does
/// not carry: one attribute each of the `<manifest>` and `<uses-sdk>` tags.
fn own_versions(
    text: &str,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let tag = |name: &str| {
        text.split('<')
            // the whole name: `<uses-sdk-library>` is another element
            .find(|e| {
                e.strip_prefix(name)
                    .is_some_and(|r| r.starts_with(|c: char| c.is_whitespace() || "/>".contains(c)))
            })
            .map(|e| &e[..e.find('>').unwrap_or(e.len())])
    };
    let a =
        |t: Option<&str>, k: &str| t.and_then(|t| crate::search::attr(t, &format!("android:{k}")));
    let (m, sdk) = (tag("manifest"), tag("uses-sdk"));
    (
        a(m, "versionCode"),
        a(m, "versionName"),
        a(sdk, "minSdkVersion"),
        a(sdk, "targetSdkVersion"),
    )
}

/// The version and SDK levels put back on the text manifest apktool wrote: the
/// `<manifest>` element gains the version attributes, a `<uses-sdk>` element is added
/// for the SDK levels. The yml wins; the APK's own (`own`, decoded) is the fallback;
/// an attribute the folder's manifest already has — someone else put it there — and a
/// value neither place carries stay as they are. A `<uses-sdk>` the manifest already
/// has is not touched.
fn yml_on_manifest(manifest: &str, yml: &str, own: Option<&str>) -> String {
    let (yc, yn, ym, yt) = yml_versions(yml);
    let (oc, on, om, ot) = own.map_or((None, None, None, None), own_versions);
    let (code, name, min, target) = (yc.or(oc), yn.or(on), ym.or(om), yt.or(ot));
    let mut attrs = String::new();
    if let Some(v) = code.filter(|_| !manifest.contains("android:versionCode=")) {
        attrs.push_str(&format!(" android:versionCode=\"{v}\""));
    }
    if let Some(v) = name.filter(|_| !manifest.contains("android:versionName=")) {
        attrs.push_str(&format!(" android:versionName=\"{v}\""));
    }
    let has_sdk = manifest.split("<uses-sdk").skip(1).any(|r| {
        // not `<uses-sdk-library>`
        r.starts_with(|c: char| c.is_whitespace() || "/>".contains(c))
    });
    let sdk = if has_sdk {
        None
    } else {
        let mut e = String::new();
        if let Some(v) = &min {
            e.push_str(&format!(" android:minSdkVersion=\"{v}\""));
        }
        if let Some(v) = &target {
            e.push_str(&format!(" android:targetSdkVersion=\"{v}\""));
        }
        (!e.is_empty()).then(|| format!("    <uses-sdk{e}/>"))
    };
    if attrs.is_empty() && sdk.is_none() {
        return manifest.to_string();
    }
    // the `<manifest` start tag: its attributes gain ours before its `>`; a `uses-sdk`
    // goes right after, the first child, where aapt2 writes it. No start tag, or no `>`
    // after it, is a manifest this cannot patch: it goes back unchanged and the
    // encoder says what is wrong with it
    let Some(open) = manifest.find("<manifest") else {
        return manifest.to_string();
    };
    let Some(gt) = manifest[open..].find('>').map(|i| open + i) else {
        return manifest.to_string();
    };
    let self_closed = manifest[..gt].ends_with('/');
    let head = &manifest[..gt - usize::from(self_closed)];
    let mut out = String::with_capacity(manifest.len() + attrs.len() + 64);
    out.push_str(head);
    out.push_str(&attrs);
    match (&sdk, self_closed) {
        (Some(sdk), _) => {
            out.push_str(">\n");
            out.push_str(sdk);
            out.push_str(if self_closed { "\n</manifest>" } else { "\n" });
        }
        (None, true) => out.push_str("/>"),
        (None, false) => out.push('>'),
    }
    out.push_str(&manifest[gt + 1..]);
    out
}

#[cfg(test)]
#[path = "../../tests/apkscope/commands_build.rs"]
mod tests;
