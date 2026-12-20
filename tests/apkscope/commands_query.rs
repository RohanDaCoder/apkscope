/// The parallel whole-APK decompile writes the same bytes as a plain sequential walk of
/// the same DEX files: two files, one class defined in both (the walk prints both), an
/// inner class with its outer (skipped — printed inside its outer) and one without
/// (printed alone). Whatever the walk writes, the widened version must match byte for
/// byte.
#[test]
fn whole_apk_decompile_matches_the_sequential_walk() {
    let hello = r#"
.class public Lcom/example/Hello;
.super Ljava/lang/Object;
.source "Hello.java"

.method public constructor <init>()V
    .locals 0
    invoke-direct {p0}, Ljava/lang/Object;-><init>()V
    return-void
.end method

.method public static greet()Ljava/lang/String;
    .locals 1
    const-string v0, "hi"
    return-object v0
.end method
"#;
    let inner = r#"
.class public Lcom/example/Hello$Inner;
.super Ljava/lang/Object;
.source "Hello.java"

.method public constructor <init>()V
    .locals 0
    invoke-direct {p0}, Ljava/lang/Object;-><init>()V
    return-void
.end method
"#;
    let other = r#"
.class public Lcom/example/Other;
.super Ljava/lang/Object;
.source "Other.java"

.method public constructor <init>()V
    .locals 0
    invoke-direct {p0}, Ljava/lang/Object;-><init>()V
    return-void
.end method
"#;
    let lone_inner = r#"
.class public Lcom/example/Solo$NoOuter;
.super Ljava/lang/Object;
.source "Solo.java"

.method public constructor <init>()V
    .locals 0
    invoke-direct {p0}, Ljava/lang/Object;-><init>()V
    return-void
.end method
"#;
    let dex1 = apkscope_core::smali::assemble(&[hello, inner], *b"035").unwrap();
    let dex2 = apkscope_core::smali::assemble(&[other, lone_inner], *b"035").unwrap();

    let dir = std::env::temp_dir().join(format!("apkscope_decomp_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let apk = dir.join("app.apk");
    {
        use std::io::Write as _;
        let mut w = zip::ZipWriter::new(std::fs::File::create(&apk).unwrap());
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, dex) in [("classes.dex", &dex1), ("classes2.dex", &dex2)] {
            w.start_file(name, opts).unwrap();
            w.write_all(dex).unwrap();
        }
        w.finish().unwrap();
    }

    let mut got = Vec::new();
    super::decompile_into(&apk.display().to_string(), None, false, &mut got).unwrap();

    // the same walk, one class at a time in DEX and class order; the globals
    // `decompile_into` set (imports, inline-decryption DEX set) serve this walk too,
    // as they would inside it
    let mut expected = Vec::new();
    for d in [&dex1, &dex2] {
        let dx = crate::dex::Dex::parse(d).unwrap();
        let nest = dx.nesting();
        for (c, parent) in nest.parent.iter().enumerate() {
            if parent.is_some() {
                continue; // printed inside its outer class
            }
            match crate::java::class(&dx, c) {
                Ok(s) => expected.extend_from_slice(format!("{s}\n").as_bytes()),
                Err(e) => {
                    expected.extend_from_slice(format!("/* class {c} failed: {e} */\n").as_bytes())
                }
            }
        }
    }
    assert_eq!(
        String::from_utf8_lossy(&got),
        String::from_utf8_lossy(&expected),
        "the parallel walk changed the output"
    );
    assert!(got.len() > 100, "the walk wrote nothing worth comparing");
    let _ = std::fs::remove_dir_all(&dir);
}
