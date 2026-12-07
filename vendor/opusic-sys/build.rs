//! Builds libopus (float, generic C, no SIMD intrinsics) with `cc`.
//! The source lists come from libopus' own *_sources.mk files.
use std::path::Path;

fn mk_list(file: &Path, var: &str) -> Vec<String> {
    let text = std::fs::read_to_string(file).expect("read .mk");
    let mut out = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        let l = line.trim();
        if !inside {
            if l.starts_with(var) && l[var.len()..].trim_start().starts_with('=') {
                inside = true;
            } else {
                continue;
            }
        }
        let cont = l.ends_with('\\');
        let body = l.split('=').last().unwrap_or("").trim_end_matches('\\');
        out.extend(body.split_whitespace().filter(|s| s.ends_with(".c")).map(str::to_owned));
        if !cont {
            break;
        }
    }
    assert!(!out.is_empty(), "{var} not found in {}", file.display());
    out
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("opus");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=opus");

    let mut files = Vec::new();
    for (mk, var) in [
        ("celt_sources.mk", "CELT_SOURCES"),
        ("silk_sources.mk", "SILK_SOURCES"),
        ("silk_sources.mk", "SILK_SOURCES_FLOAT"),
        ("opus_sources.mk", "OPUS_SOURCES"),
        ("opus_sources.mk", "OPUS_SOURCES_FLOAT"),
    ] {
        files.extend(mk_list(&root.join(mk), var));
    }

    let mut b = cc::Build::new();
    // Always optimised: an unoptimised codec is too slow for a live call.
    b.warnings(false)
        .opt_level(2)
        .include(root.join("include"))
        .include(root.join("celt"))
        .include(root.join("silk"))
        .include(root.join("silk/float"))
        .include(&root)
        .define("OPUS_BUILD", None)
        .define("USE_ALLOCA", None)
        .define("HAVE_LRINTF", None)
        .define("PACKAGE_VERSION", "\"1.5-hafif\"");
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if msvc {
        // lrintf exists in the UCRT; alloca comes from <malloc.h> (stack_alloc.h).
        b.flag_if_supported("/wd4244");
    } else {
        b.define("HAVE_ALLOCA_H", None);
    }
    for f in &files {
        b.file(root.join(f));
    }
    b.compile("opus");
}
