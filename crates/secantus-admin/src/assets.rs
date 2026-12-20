//! The static files, compiled into the binary.
//!
//! A request names one of these exactly or gets a 404: there is no
//! directory behind `/static/` to walk out of.

/// One embedded file.
pub struct Asset {
    pub content_type: &'static str,
    pub body: &'static [u8],
}

const CSS: &str = "text/css; charset=utf-8";
const JS: &str = "text/javascript; charset=utf-8";

macro_rules! asset {
    ($path:literal, $content_type:expr) => {
        (
            $path,
            Asset {
                content_type: $content_type,
                body: include_bytes!(concat!("../static/", $path)),
            },
        )
    };
}

/// Every file `/static/` serves, by its path under it.
static ASSETS: &[(&str, Asset)] = &[
    asset!("css/admin.css", CSS),
    asset!("js/htmx.min.js", JS),
    asset!("js/chart.umd.min.js", JS),
    asset!("js/json-pretty.js", JS),
    asset!("js/modal-shell.js", JS),
    asset!("js/query-page.js", JS),
    asset!("js/alpine.min.js", JS),
];

/// The file at `/static/<name>`, if there is one.
pub fn find(name: &str) -> Option<&'static Asset> {
    ASSETS
        .iter()
        .find(|(path, _)| *path == name)
        .map(|(_, a)| a)
}

/// A validator for `body`: it changes when the file does, so a browser that
/// kept the last build's copy asks again and gets this one.
pub fn etag(body: &[u8]) -> String {
    // FNV-1a, 64-bit: stable across builds and platforms, which the standard
    // library's hasher does not promise to be.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in body {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("\"{hash:016x}-{:x}\"", body.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_script_the_chrome_names_is_embedded() {
        let base = include_str!("../templates/base.html");
        let mut named = 0;
        for part in base.split("\"/static/").skip(1) {
            let name = part.split('"').next().unwrap();
            assert!(find(name).is_some(), "base.html names /static/{name}");
            named += 1;
        }
        assert_eq!(named, 7, "the stylesheet and six scripts");
    }

    #[test]
    fn only_an_exact_name_is_served() {
        assert!(find("css/admin.css").is_some());
        assert!(find("css/../css/admin.css").is_none());
        assert!(find("").is_none());
        assert!(find("css/").is_none());
    }

    #[test]
    fn the_validator_follows_the_content() {
        assert_eq!(etag(b"abc"), etag(b"abc"));
        assert_ne!(etag(b"abc"), etag(b"abd"));
    }
}
