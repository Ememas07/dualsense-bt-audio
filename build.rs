use std::path::{Path, PathBuf};

fn parse_mk_sources(root: &Path, mk_file: &str, var_name: &str) -> Vec<PathBuf> {
    let text = std::fs::read_to_string(root.join(mk_file))
        .unwrap_or_else(|e| panic!("failed to read {mk_file}: {e}"));
    let mut sources = Vec::new();
    let mut in_var = false;
    for raw in text.lines() {
        let line = raw.trim();
        if !in_var {
            if let Some(rest) = line.strip_prefix(var_name)
                && let Some(rhs) = rest.trim_start().strip_prefix('=')
            {
                in_var = true;
                for tok in rhs.split_whitespace().filter(|t| *t != "\\") {
                    sources.push(root.join(tok));
                }
                if !line.ends_with('\\') {
                    in_var = false;
                }
            }
            continue;
        }
        for tok in line.split_whitespace().filter(|t| *t != "\\") {
            sources.push(root.join(tok));
        }
        if !line.ends_with('\\') {
            in_var = false;
        }
    }
    sources
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("third-party")
        .join("opus-1.5.2");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", root.display());

    if !root.join("include").join("opus.h").exists() {
        panic!("vendored libopus sources missing at {}", root.display());
    }

    let mut sources = Vec::new();
    sources.extend(parse_mk_sources(&root, "celt_sources.mk", "CELT_SOURCES"));
    sources.extend(parse_mk_sources(&root, "silk_sources.mk", "SILK_SOURCES"));
    sources.extend(parse_mk_sources(
        &root,
        "silk_sources.mk",
        "SILK_SOURCES_FLOAT",
    ));
    sources.extend(parse_mk_sources(&root, "opus_sources.mk", "OPUS_SOURCES"));
    sources.extend(parse_mk_sources(
        &root,
        "opus_sources.mk",
        "OPUS_SOURCES_FLOAT",
    ));

    let mut build = cc::Build::new();
    build
        .include(root.join("include"))
        .include(&root)
        .include(root.join("celt"))
        .include(root.join("silk"))
        .include(root.join("silk").join("float"))
        .include(root.join("src"))
        .define("OPUS_BUILD", None)
        .define("USE_ALLOCA", None)
        .define("HAVE_LRINTF", None)
        .define("HAVE_LRINT", None)
        .define("ENABLE_HARDENING", None)
        .warnings(false)
        .opt_level(2);

    for src in sources {
        build.file(src);
    }

    build.compile("opus");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let icon = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets")
            .join("icon.ico");
        println!("cargo:rerun-if-changed={}", icon.display());
        if icon.exists() {
            let mut res = winresource::WindowsResource::new();
            res.set_icon(icon.to_str().expect("icon path must be UTF-8"));
            res.set("ProductName", "DualSense BT Audio");
            res.set(
                "FileDescription",
                "Stream any Windows audio device to a Sony DualSense speaker and HD haptics",
            );
            res.compile().expect("failed to compile Windows resources");
        }
    }
}
