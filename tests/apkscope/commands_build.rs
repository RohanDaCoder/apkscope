use super::*;
use crate::cli::Cli;
use clap::Parser;

/// A bundle input builds to a bundle: an `.apk` output name would silently drop every split,
/// which is what this fix is about, so build refuses it before doing any work.
#[test]
fn bundle_build_needs_a_bundle_output() {
    let cli =
        Cli::try_parse_from(["apkscope", "build", "app.xapk", "out.apk"]).expect("should parse");
    let crate::cli::Cmd::Build(a) = cli.cmd.expect("a subcommand") else {
        panic!("expected build");
    };
    let err = build(&a).unwrap_err();
    assert!(err.contains("bundle"), "{err}");
    assert!(err.contains(".xapk"), "{err}");
}

/// A bundle output with a bundle input builds; a plain `.apk` input stays a plain build.
#[test]
fn bundle_output_accepted_for_bundles_only() {
    // --no-sign: the default debug key must not be created in the profile / %APPDATA%
    // as a side effect of a test that only checks the argument handling
    let cli = Cli::try_parse_from(["apkscope", "build", "app.xapk", "out.xapk", "--no-sign"])
        .expect("should parse");
    let crate::cli::Cmd::Build(a) = cli.cmd.expect("a subcommand") else {
        panic!("expected build");
    };
    // app.xapk does not exist: the output-name check must pass and the file open must fail
    let err = build(&a).unwrap_err();
    assert!(
        !err.contains("bundle") || err.contains("app.xapk: "),
        "{err}"
    );
}

/// An `apktool.yml` as apktool 2.7 writes it, `versionInfo` and `sdkInfo` included: the
/// version and SDK levels apktool keeps out of the manifest it writes.
const YML: &str = r#"!!brut.androlib.meta.MetaInfo
apkFileName: app.apk
compressionType: false
isFrameworkApk: false
packageInfo:
  renamedPackage: null
  forcedPackageId: '127'
sdkInfo:
  minSdkVersion: '14'
  targetSdkVersion: '33'
versionInfo:
  versionCode: '21'
  versionName: '2.1'
sharedLibrary: false
sparseResources: false
unknownFiles: {}
usesFramework:
  ids:
  - 1
  tag: null
version: 2.7.0
"#;

/// The text manifest apktool writes: the package, and not the version or the SDK levels —
/// those live in `apktool.yml` and reach the APK only through aapt2's flags.
const APKTOOL_MANIFEST: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android" package="com.example.app">
</manifest>
"#;

/// The manifest the fixture APK carries: its own version and SDK levels, which a
/// `--res` build from an apktool folder must not lose (#98).
const OWN_MANIFEST: &str = r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android" package="com.example.app" android:versionCode="21" android:versionName="2.1">
  <uses-sdk android:minSdkVersion="14" android:targetSdkVersion="33"/>
</manifest>
"#;

/// The fixture APK: the manifest above, encoded, and a table with one string, the way
/// the apkscope tools themselves build one.
fn fixture(dir: &std::path::Path) {
    use apkscope_core::table::{
        Chunk, Entry, EntryValue, Package, Spec, StringPool, Table, Type, Value, config,
    };
    use std::io::Write;

    let pool = |strings: &[&str]| StringPool {
        utf8: true,
        sorted: false,
        strings: strings.iter().map(|s| s.to_string()).collect(),
        styles: vec![],
    };
    let string = |i| {
        Some(Entry {
            flags: 0,
            key: 0,
            value: EntryValue::Simple(Value {
                ty: Value::STRING,
                data: i,
            }),
        })
    };
    let table = Table {
        strings: pool(&["Example app"]),
        packages: vec![Package {
            id: 0x7f,
            name: "com.example.app".into(),
            last_public_type: 0,
            last_public_key: 0,
            type_id_offset: 0,
            types: pool(&["string"]),
            keys: pool(&["app_name"]),
            chunks: vec![
                Chunk::Spec(Spec {
                    id: 1,
                    res0: 0,
                    res1: 2,
                    flags: vec![],
                }),
                Chunk::Type(Type {
                    id: 1,
                    flags: 0,
                    reserved: 0,
                    config: config::default(),
                    entries: vec![string(0)],
                }),
            ],
        }],
    };
    let manifest =
        apkscope_core::axml::encode(OWN_MANIFEST, None, &apkscope_core::res::Names::new(&table))
            .unwrap();
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let stored =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    z.start_file("AndroidManifest.xml", stored).unwrap();
    z.write_all(&manifest).unwrap();
    z.start_file("resources.arsc", stored).unwrap();
    z.write_all(&apkscope_core::table::write(&table)).unwrap();
    std::fs::write(dir.join("app.apk"), z.finish().unwrap().into_inner()).unwrap();
}

/// An apktool folder: `apktool.yml` and the text manifest, `yml` in place of the
/// version block.
fn apktool_folder(dir: &std::path::Path, yml: &str) -> String {
    let folder = dir.join("apktool");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("apktool.yml"), yml).unwrap();
    std::fs::write(folder.join("AndroidManifest.xml"), APKTOOL_MANIFEST).unwrap();
    folder.display().to_string()
}

/// `build --res` on the apktool folder, unsigned, and the rebuilt manifest decoded.
fn rebuilt_manifest(dir: &std::path::Path, yml: &str) -> String {
    fixture(dir);
    let res = apktool_folder(dir, yml);
    let out = dir.join("out.apk").display().to_string();
    build(&BuildArgs {
        input: dir.join("app.apk").display().to_string(),
        output: out.clone(),
        put: vec![],
        delete: vec![],
        res: Some(res),
        string: vec![],
        smali: vec![],
        manifest: None,
        sign: crate::cli::SignArgs {
            key: None,
            cert: None,
            ks: None,
            ks_pass: None,
            ks_key_pass: None,
            ks_alias: None,
            no_sign: true,
        },
    })
    .unwrap();
    let data = crate::quick::read_entry(&out, "AndroidManifest.xml")
        .unwrap()
        .unwrap();
    apkscope_core::res::decode_xml(&data, None).unwrap()
}

#[test]
fn yml_reader_takes_the_two_headings() {
    let (code, name, min, target) = yml_versions(YML);
    assert_eq!(code.as_deref(), Some("21"));
    assert_eq!(name.as_deref(), Some("2.1"));
    assert_eq!(min.as_deref(), Some("14"));
    assert_eq!(target.as_deref(), Some("33"));
    // a key the file does not carry (older apktool writes fewer) is None, and the
    // headings' neighbours — packageInfo, usesFramework, the top-level version — are
    // not taken for one
    let (code, name, min, target) =
        yml_versions("version: 2.7.0\nsdkInfo:\n  minSdkVersion: '14'\n");
    assert_eq!(code, None);
    assert_eq!(name, None);
    assert_eq!(min.as_deref(), Some("14"));
    assert_eq!(target, None);
}

#[test]
fn yml_puts_the_version_and_sdk_back_on_the_manifest() {
    let patched = yml_on_manifest(APKTOOL_MANIFEST, YML, Some(OWN_MANIFEST));
    assert!(patched.contains("android:versionCode=\"21\""), "{patched}");
    assert!(patched.contains("android:versionName=\"2.1\""), "{patched}");
    assert!(
        patched
            .contains("<uses-sdk android:minSdkVersion=\"14\" android:targetSdkVersion=\"33\"/>"),
        "{patched}"
    );
    // what the manifest already has is not added twice, and a uses-sdk it has is not
    // replaced
    let full = "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\" package=\"a\" android:versionCode=\"7\">\n  <uses-sdk android:minSdkVersion=\"9\"/>\n</manifest>";
    let patched = yml_on_manifest(full, YML, None);
    assert_eq!(patched.matches("versionCode=").count(), 1, "{patched}");
    assert_eq!(patched.matches("uses-sdk").count(), 1, "{patched}");
    assert!(patched.contains("minSdkVersion=\"9\""), "{patched}");
}

#[test]
fn yml_values_are_yaml_scalars_and_land_as_xml() {
    // apktool writes a plain `null` for an app without a version name: not the text "null"
    let (code, name, ..) = yml_versions("versionInfo:\n  versionCode: 7\n  versionName: null\n");
    assert_eq!((code.as_deref(), name), (Some("7"), None));
    // a quoted one is text, and what XML reserves is escaped
    let name = |v: &str| yml_versions(&format!("versionInfo:\n  versionName: {v}\n")).1;
    assert_eq!(name("'null'").as_deref(), Some("null"));
    assert_eq!(name("'it''s'").as_deref(), Some("it's"));
    assert_eq!(name("1.0 <a&b>").as_deref(), Some("1.0 &lt;a&amp;b&gt;"));
    assert_eq!(name(r#""a \"b\"""#).as_deref(), Some("a &quot;b&quot;"));
}

#[test]
fn uses_sdk_library_is_not_uses_sdk() {
    let m = "<manifest package=\"a\">\n  <uses-sdk-library android:name=\"x\"/>\n</manifest>";
    let patched = yml_on_manifest(m, YML, None);
    assert!(
        patched.contains("<uses-sdk android:minSdkVersion=\"14\""),
        "{patched}"
    );
    let own = "<manifest package=\"a\"><uses-sdk-library android:minSdkVersion=\"1\"/><uses-sdk android:minSdkVersion=\"9\"/></manifest>";
    assert_eq!(own_versions(own).2.as_deref(), Some("9"));
}

/// #98: a `--res` build from an apktool folder keeps the app's version and SDK levels —
/// read from `apktool.yml`, where apktool keeps them — and an edited `versionCode` in
/// the yml lands in the rebuilt manifest.
#[test]
fn an_apktool_folder_build_keeps_the_version_and_sdk_levels() {
    let dir = std::env::temp_dir().join(format!("apkscope-yml-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    // the four values, from the yml
    let manifest = rebuilt_manifest(&dir, YML);
    assert!(
        manifest.contains("android:versionCode=\"21\""),
        "{manifest}"
    );
    assert!(
        manifest.contains("android:versionName=\"2.1\""),
        "{manifest}"
    );
    assert!(
        manifest.contains("android:minSdkVersion=\"14\""),
        "{manifest}"
    );
    assert!(
        manifest.contains("android:targetSdkVersion=\"33\""),
        "{manifest}"
    );

    // an edited versionCode in the yml lands: that is where an apktool user bumps it
    let edited = YML.replace("versionCode: '21'", "versionCode: '99'");
    let manifest = rebuilt_manifest(&dir, &edited);
    assert!(
        manifest.contains("android:versionCode=\"99\""),
        "{manifest}"
    );
    assert!(
        manifest.contains("android:versionName=\"2.1\""),
        "{manifest}"
    );

    // an older apktool that writes no versionInfo / sdkInfo: the APK's own four stay
    let older = "!!brut.androlib.meta.MetaInfo\napkFileName: app.apk\nversion: 2.4.0\n";
    let manifest = rebuilt_manifest(&dir, older);
    assert!(
        manifest.contains("android:versionCode=\"21\""),
        "{manifest}"
    );
    assert!(
        manifest.contains("android:versionName=\"2.1\""),
        "{manifest}"
    );
    assert!(
        manifest.contains("android:minSdkVersion=\"14\""),
        "{manifest}"
    );
    assert!(
        manifest.contains("android:targetSdkVersion=\"33\""),
        "{manifest}"
    );

    // a yml with one key only: that key from the yml, the rest the APK's own
    let one = "versionInfo:\n  versionCode: '30'\n";
    let manifest = rebuilt_manifest(&dir, one);
    assert!(
        manifest.contains("android:versionCode=\"30\""),
        "{manifest}"
    );
    assert!(
        manifest.contains("android:versionName=\"2.1\""),
        "{manifest}"
    );
    assert!(
        manifest.contains("android:minSdkVersion=\"14\""),
        "{manifest}"
    );
    assert!(
        manifest.contains("android:targetSdkVersion=\"33\""),
        "{manifest}"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}
