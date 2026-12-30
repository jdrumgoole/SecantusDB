//! Builds the collation part of ICU 57.1 and the shim into one static library.

use std::env;
use std::path::{Path, PathBuf};

// The files of ICU's common/Makefile.in and i18n/Makefile.in that the shim reaches, by the
// linker's symbols, with DEFINES below. wintz.c is reached on Windows only.
const COMMON: &[&str] = &[
    "putil.cpp",
    "umath.c",
    "uinvchar.c",
    "umutex.cpp",
    "ucln_cmn.cpp",
    "uobject.cpp",
    "cmemory.c",
    "charstr.cpp",
    "udata.cpp",
    "ucmndata.c",
    "udatamem.c",
    "umapfile.c",
    "udataswp.c",
    "ucol_swp.cpp",
    "utrace.c",
    "uhash.c",
    "uenum.c",
    "ustrenum.cpp",
    "uvector.cpp",
    "uvectr32.cpp",
    "uvectr64.cpp",
    "resource.cpp",
    "uresbund.cpp",
    "uresdata.cpp",
    "locmap.c",
    "uloc.cpp",
    "locid.cpp",
    "locdispnames.cpp",
    "locresdata.cpp",
    "bytestream.cpp",
    "stringpiece.cpp",
    "bytestrie.cpp",
    "ucharstrie.cpp",
    "ucharstrieiterator.cpp",
    "appendable.cpp",
    "unistr.cpp",
    "utf_impl.c",
    "ustring.cpp",
    "cstring.c",
    "ustrtrns.cpp",
    "normalizer2impl.cpp",
    "normalizer2.cpp",
    "uiter.cpp",
    "patternprops.cpp",
    "propname.cpp",
    "utrie.cpp",
    "utrie2.cpp",
    "utrie2_builder.cpp",
    "bmpset.cpp",
    "unisetspan.cpp",
    "uset.cpp",
    "uniset.cpp",
    "usetiter.cpp",
    "unifilt.cpp",
    "unifunct.cpp",
    "uarrsort.c",
    "util.cpp",
    "ulist.c",
    "uloc_tag.c",
    "sharedobject.cpp",
    "unifiedcache.cpp",
    "uloc_keytype.cpp",
    "wintz.c",
];

const I18N: &[&str] = &[
    "ucln_in.cpp",
    "coleitr.cpp",
    "coll.cpp",
    "sortkey.cpp",
    "bocsu.cpp",
    "ucol.cpp",
    "ucol_res.cpp",
    "collation.cpp",
    "collationsettings.cpp",
    "collationdata.cpp",
    "collationtailoring.cpp",
    "collationdatareader.cpp",
    "collationdatawriter.cpp",
    "collationfcd.cpp",
    "collationiterator.cpp",
    "utf16collationiterator.cpp",
    "utf8collationiterator.cpp",
    "uitercollationiterator.cpp",
    "collationsets.cpp",
    "collationcompare.cpp",
    "collationfastlatin.cpp",
    "collationkeys.cpp",
    "rulebasedcollator.cpp",
    "collationroot.cpp",
];

// Collation, locales and normalisation only. The data comes from udata_setCommonData, never a
// file, and text is UTF-8, so no converters. The suffix goes into every C symbol and into the
// C++ namespace: a system ICU in the same process keeps its own.
const DEFINES: &[(&str, &str)] = &[
    ("U_COMMON_IMPLEMENTATION", "1"),
    ("U_I18N_IMPLEMENTATION", "1"),
    ("U_STATIC_IMPLEMENTATION", "1"),
    ("U_CHARSET_IS_UTF8", "1"),
    ("U_LIB_SUFFIX_C_NAME", "_secantus"),
    ("U_ENABLE_DYLOAD", "0"),
    ("U_CHECK_DYLOAD", "0"),
    ("UCONFIG_ONLY_COLLATION", "1"),
    ("UCONFIG_NO_CONVERSION", "1"),
    ("UCONFIG_NO_FILE_IO", "1"),
    ("UCONFIG_NO_SERVICE", "1"),
    ("UCONFIG_NO_FILTERED_BREAK_ITERATION", "1"),
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=DOCS_RS");
    // docs.rs has no use for the library, and its builder may lack a C++ compiler.
    if env::var_os("DOCS_RS").is_some() {
        return;
    }
    let root = icu_root();
    let source = root.join("source");
    let endian = env::var("CARGO_CFG_TARGET_ENDIAN").unwrap();
    let data = root.join("data").join(if endian == "big" {
        "icudt57b.dat"
    } else {
        "icudt57l.dat"
    });
    for path in [&source, &data] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    println!("cargo:rerun-if-changed=shim/shim.cpp");
    println!("cargo:rustc-env=SECANTUS_ICU_DATA={}", data.display());
    println!("cargo:rustc-cfg=secantus_icu_built");

    let paths = |dir: &str, names: &[&str]| -> Vec<PathBuf> {
        names.iter().map(|n| source.join(dir).join(n)).collect()
    };
    let mut all = paths("common", COMMON);
    all.extend(paths("i18n", I18N));
    all.push(source.join("stubdata/stubdata.c"));
    let is_c = |p: &PathBuf| p.extension().is_some_and(|e| e == "c");
    let (c, cpp): (Vec<_>, Vec<_>) = all.into_iter().partition(is_c);

    // C++ first: a linker reads static libraries once, in order.
    base(&source)
        .cpp(true)
        .std("c++17")
        .files(cpp)
        .file("shim/shim.cpp")
        .compile("secantus_icu");
    base(&source).files(c).compile("secantus_icu_c");
    link_cpp_runtime();
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-lib=advapi32"); // wintz.c reads the registry
    }
}

fn icu_root() -> PathBuf {
    let here = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let packaged = here.join("icu4c-57.1");
    let shared = here.join("../../vendor/icu4c-57.1");
    if packaged.is_dir() {
        packaged
    } else if shared.is_dir() {
        shared
    } else {
        panic!(
            "no ICU sources at {} or {}",
            packaged.display(),
            shared.display()
        )
    }
}

fn base(source: &Path) -> cc::Build {
    let mut b = cc::Build::new();
    // The Rust flags may ask for PGO, and its profile runtime must not reach this code.
    b.inherit_rustflags(false)
        .opt_level(2)
        .debug(false)
        .warnings(false)
        .cpp_link_stdlib(None)
        .include(source.join("common"))
        .include(source.join("i18n"));
    for (name, value) in DEFINES {
        b.define(name, *value);
    }
    if b.get_compiler().is_like_msvc() {
        b.flag("/utf-8").flag("/w");
    } else {
        b.flag("-w");
    }
    b
}

// The static libstdc++ on glibc Linux when the compiler has one, so that the binary runs where
// no or an older libstdc++ is installed.
fn link_cpp_runtime() {
    let var = |n: &str| env::var(n).unwrap_or_default();
    match (
        var("CARGO_CFG_TARGET_OS").as_str(),
        var("CARGO_CFG_TARGET_ENV").as_str(),
    ) {
        (_, "msvc") => {}
        ("linux", "gnu") => {
            match static_libstdcxx() {
                Some(dir) => {
                    println!("cargo:rustc-link-search=native={}", dir.display());
                    println!("cargo:rustc-link-lib=static:-bundle=stdc++");
                }
                None => println!("cargo:rustc-link-lib=stdc++"),
            }
            println!("cargo:rustc-link-lib=dl");
        }
        ("macos" | "ios" | "freebsd" | "openbsd", _) => println!("cargo:rustc-link-lib=c++"),
        _ => println!("cargo:rustc-link-lib=stdc++"),
    }
}

fn static_libstdcxx() -> Option<PathBuf> {
    let cxx = cc::Build::new()
        .cpp(true)
        .inherit_rustflags(false)
        .get_compiler();
    let out = cxx
        .to_command()
        .arg("-print-file-name=libstdc++.a")
        .output()
        .ok()?;
    let path = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
    // A compiler without the file prints the bare name back.
    (path.is_absolute() && path.is_file()).then(|| path.parent().unwrap().to_path_buf())
}
