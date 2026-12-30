//! Builds snappy, zstd and zlib as three static libraries, and tells dependent build scripts
//! where the headers are: DEP_SECANTUS_COMPRESSORS_{SNAPPY,ZSTD,ZLIB}_INCLUDE.

use std::path::{Path, PathBuf};
use std::{env, fs};

struct Target {
    os: String,
    env: String,
    arch: String,
    big_endian: bool,
}

impl Target {
    fn msvc(&self) -> bool {
        self.env == "msvc"
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=DOCS_RS");
    if env::var_os("DOCS_RS").is_some() {
        return;
    }
    let var = |n: &str| env::var(n).unwrap_or_default();
    let target = Target {
        os: var("CARGO_CFG_TARGET_OS"),
        env: var("CARGO_CFG_TARGET_ENV"),
        arch: var("CARGO_CFG_TARGET_ARCH"),
        big_endian: var("CARGO_CFG_TARGET_ENDIAN") == "big",
    };
    snappy(&source("snappy"), &target);
    zstd(&source("zstandard").join("lib"), &target);
    zlib(&source("zlib"), &target);
    link_cpp_runtime(&target);
}

fn source(name: &str) -> PathBuf {
    let here = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let packaged = here.join(name);
    let shared = here.join("../../vendor").join(name);
    let dir = if packaged.is_dir() {
        packaged
    } else if shared.is_dir() {
        // Dependents read this path from another directory, and it should look like one.
        let root = here.parent().and_then(Path::parent).unwrap_or(&here);
        root.join("vendor").join(name)
    } else {
        panic!(
            "no {name} sources at {} or {}",
            packaged.display(),
            shared.display()
        )
    };
    println!("cargo:rerun-if-changed={}", dir.display());
    dir
}

fn base() -> cc::Build {
    let mut b = cc::Build::new();
    // The Rust flags may ask for PGO, and its profile runtime must not reach this code.
    b.inherit_rustflags(false)
        .opt_level(2)
        .debug(false)
        .warnings(false)
        .cpp_link_stdlib(None)
        .define("NDEBUG", None);
    if b.get_compiler().is_like_msvc() {
        b.flag("/w");
    } else {
        b.flag("-w");
    }
    b
}

fn snappy(dir: &Path, t: &Target) {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("snappy");
    fs::create_dir_all(&out).unwrap();
    let write = |name: &str, text: String| fs::write(out.join(name), text).unwrap();
    write("config.h", snappy_config(dir, t));
    write("snappy-stubs-public.h", snappy_public(dir, t));

    let mut b = base();
    b.cpp(true)
        .std("c++17")
        .define("HAVE_CONFIG_H", None)
        .include(&out)
        .include(dir);
    if !t.msvc() {
        b.flag("-fno-exceptions").flag("-fno-rtti");
        match (t.arch.as_str(), t.os.as_str()) {
            ("x86_64", _) => _ = b.flag("-mssse3").flag("-msse4.2"),
            ("aarch64", "linux") => _ = b.flag("-march=armv8-a+crc"),
            _ => {}
        }
    }
    for f in [
        "snappy.cc",
        "snappy-c.cc",
        "snappy-sinksource.cc",
        "snappy-stubs-internal.cc",
    ] {
        b.file(dir.join(f));
    }
    b.compile("secantus_snappy");
    println!("cargo:snappy_include={}", dir.display());
}

// What snappy's CMake build would find on the target, from its own template. The compressed
// bytes do not depend on these: see patches/0001 in the snappy directory.
fn snappy_config(dir: &Path, t: &Target) -> String {
    let unix = env::var_os("CARGO_CFG_UNIX").is_some();
    let x86 = t.arch == "x86_64";
    let arm = t.arch == "aarch64" && !t.msvc();
    let value = |name: &str| match name {
        "HAVE_ATTRIBUTE_ALWAYS_INLINE" | "HAVE_BUILTIN_CTZ" | "HAVE_BUILTIN_EXPECT" => !t.msvc(),
        "HAVE_FUNC_MMAP"
        | "HAVE_FUNC_SYSCONF"
        | "HAVE_SYS_MMAN_H"
        | "HAVE_SYS_RESOURCE_H"
        | "HAVE_SYS_TIME_H"
        | "HAVE_SYS_UIO_H"
        | "HAVE_UNISTD_H" => unix,
        "HAVE_WINDOWS_H" => t.os == "windows",
        // For snappy's own benchmarks.
        "HAVE_LIBLZO2" | "HAVE_LIBZ" | "HAVE_LIBLZ4" => false,
        "SNAPPY_HAVE_SSSE3" | "SNAPPY_HAVE_X86_CRC32" => x86,
        // Not every x86-64 with SSE4.2 has it.
        "SNAPPY_HAVE_BMI2" => false,
        "SNAPPY_HAVE_NEON" => arm && !t.big_endian,
        // arm64 Macs all have the CRC extension; elsewhere only the flag above promises it.
        "SNAPPY_HAVE_NEON_CRC32" => arm && matches!(t.os.as_str(), "linux" | "macos"),
        "SNAPPY_IS_BIG_ENDIAN" => t.big_endian,
        other => panic!("snappy's config.h.in has {other}, which this build does not know"),
    };
    let mut text = String::new();
    for line in read(&dir.join("cmake/config.h.in")).lines() {
        match line.strip_prefix("#cmakedefine01 ") {
            Some(name) => {
                let on = u8::from(value(name.trim()));
                text += &format!("#define {} {on}\n", name.trim());
            }
            None => text += &format!("{line}\n"),
        }
    }
    text
}

fn snappy_public(dir: &Path, t: &Target) -> String {
    let uio = if t.os == "windows" { "0" } else { "1" };
    let text = read(&dir.join("snappy-stubs-public.h.in"))
        .replace("${HAVE_SYS_UIO_H_01}", uio)
        .replace("${PROJECT_VERSION_MAJOR}", "1")
        .replace("${PROJECT_VERSION_MINOR}", "1")
        .replace("${PROJECT_VERSION_PATCH}", "10");
    assert!(
        !text.contains("${"),
        "snappy-stubs-public.h.in has a variable left"
    );
    text
}

fn zstd(lib: &Path, t: &Target) {
    let mut b = base();
    b.include(lib)
        .define("ZSTD_LEGACY_SUPPORT", "0")
        // zstd carries xxhash; the prefix keeps it apart from any other copy.
        .define("XXH_NAMESPACE", "ZSTD_");
    for part in [
        "common",
        "compress",
        "decompress",
        "dictBuilder",
        "deprecated",
    ] {
        b.files(c_files(&lib.join(part)));
    }
    if t.os == "windows" {
        b.define("ZSTD_DISABLE_ASM", "1");
    } else {
        // Empty on anything but x86-64.
        b.file(lib.join("decompress/huf_decompress_amd64.S"));
    }
    b.compile("secantus_zstd");
    println!("cargo:zstd_include={}", lib.display());
}

fn zlib(dir: &Path, t: &Target) {
    let mut b = base();
    b.include(dir).files(c_files(dir));
    if t.os != "windows" {
        b.define("HAVE_UNISTD_H", "1").define("HAVE_STDARG_H", "1");
        b.define("_LARGEFILE64_SOURCE", "1");
    }
    b.compile("secantus_zlib");
    println!("cargo:zlib_include={}", dir.display());
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

// Sorted, so that the archive does not depend on the file system.
fn c_files(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    let mut files: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
    files.retain(|p| p.extension().is_some_and(|e| e == "c"));
    files.sort();
    files
}

// snappy is C++. The static libstdc++ on glibc Linux when the compiler has one, so that the
// binary runs where no or an older libstdc++ is installed.
fn link_cpp_runtime(t: &Target) {
    if t.msvc() {
        return;
    }
    match (t.os.as_str(), t.env.as_str()) {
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
