//! The token gate (`middleware.py`).
//!
//! The console listens on loopback by default, and still asks for a token:
//! any process of any user on the machine can reach a loopback port, and so
//! can a page in the operator's browser. The token is made per launch from
//! the operating system's random source and printed, in the console's URL,
//! by the server that starts it.
//!
//! A request presents it, first match wins, as:
//!
//! 1. `?t=<token>`: the URL the server prints.
//! 2. the `X-Admin-Token` header: scripts.
//! 3. the `secantus-admin-token` cookie, set on the first request that
//!    passes, so navigation needs no parameter.
//!
//! `/healthz` and `/static/` are open: they say nothing about the data.

use std::io;

use base64::Engine as _;
use rand::TryRngCore as _;
use subtle::ConstantTimeEq as _;

use crate::http::Request;

pub const COOKIE_NAME: &str = "secantus-admin-token";
pub const HEADER_NAME: &str = "X-Admin-Token";
pub const QUERY_NAME: &str = "t";
/// The hidden field a form of the console's carries the token in.
pub const FORM_FIELD: &str = "admin_token";

/// Bytes of randomness in a generated token: 256 bits.
const TOKEN_BYTES: usize = 32;

/// A new token from the operating system's random source, URL-safe. An error
/// (the source is unavailable) is returned, never papered over with a
/// weaker one.
pub fn generate_token() -> io::Result<String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|e| io::Error::other(format!("no random bytes for the admin token: {e}")))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// What the gate makes of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// An open path: no token asked for, none looked at.
    Open,
    /// The token was presented. `set_cookie` when the request did not
    /// already carry it as its cookie.
    Granted { set_cookie: bool },
    /// No token, or the wrong one.
    Denied,
}

/// The gate: one token, fixed for the life of the listener.
pub struct Gate {
    token: String,
}

impl Gate {
    /// A gate that admits `token`. An empty token would admit a request that
    /// presents none, so it is refused.
    pub fn new(token: String) -> Result<Gate, String> {
        if token.is_empty() {
            return Err("admin token must be a non-empty string".to_string());
        }
        Ok(Gate { token })
    }

    /// The token, for the URL the server prints.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Whether `path` is served without the token. The path is the request
    /// line's, exactly as sent: nothing derived from the `Host` header and
    /// nothing normalised, so no spelling of another path lands here.
    pub fn is_open(path: &str) -> bool {
        path == "/healthz" || path.starts_with("/static/")
    }

    fn matches(&self, presented: &str) -> bool {
        // Constant time in the token's content, so a response's timing does
        // not narrow the token a byte at a time. (Its length is not secret.)
        presented.as_bytes().ct_eq(self.token.as_bytes()).into()
    }

    /// Judge `request`.
    pub fn check(&self, request: &Request) -> Verdict {
        if Gate::is_open(&request.path) {
            return Verdict::Open;
        }
        let cookie = request.cookie(COOKIE_NAME);
        // The first carrier that is present and not empty is the one
        // judged: a wrong `?t=` is not rescued by a right cookie.
        let presented = [
            request.query(QUERY_NAME),
            request.header(HEADER_NAME),
            cookie.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty());
        match presented {
            Some(value) if self.matches(value) => Verdict::Granted {
                set_cookie: !cookie.as_deref().is_some_and(|c| self.matches(c)),
            },
            _ => Verdict::Denied,
        }
    }

    /// Whether `request`, which changes something (any method but `GET`
    /// and `HEAD`), was made by the console's own pages or by a script
    /// that holds the token: never by another site in the operator's
    /// browser.
    ///
    /// The cookie cannot say so: a browser attaches it by itself. So such
    /// a request must carry the token where only its maker can put it, in
    /// the `X-Admin-Token` header or in the form's hidden `admin_token`
    /// field (`form_token`), and the cookie and `?t=` are not looked at.
    /// And where the browser says where the request came from
    /// (`Sec-Fetch-Site`, `Origin`), it must be this console.
    pub fn allows_write(&self, request: &Request, form_token: Option<&str>) -> Result<(), String> {
        if let Some(site) = request.header("Sec-Fetch-Site") {
            // `none`: typed or bookmarked, no site behind it.
            if !site.eq_ignore_ascii_case("same-origin") && !site.eq_ignore_ascii_case("none") {
                return Err(format!("the request came from another site ({site})"));
            }
        }
        if let Some(origin) = request.header("Origin") {
            // A browser hides the origin of a form it submits from a page
            // served with `Referrer-Policy: no-referrer`, as every page of
            // this console is: Chrome sends `Origin: null` with
            // `Sec-Fetch-Site: same-origin` (measured, Chromium 1228,
            // 2026-12-20; refusing it refused every form of the console,
            // the login among them). `null` is taken on the word of
            // `Sec-Fetch-Site`, which a page cannot set, and never alone.
            let same_origin_by_fetch_metadata = origin == "null"
                && request
                    .header("Sec-Fetch-Site")
                    .is_some_and(|site| site.eq_ignore_ascii_case("same-origin"));
            let host = request.header("Host").unwrap_or_default();
            let authority = origin.split_once("://").map(|(_, rest)| rest);
            if !same_origin_by_fetch_metadata
                && (host.is_empty() || !authority.is_some_and(|a| a.eq_ignore_ascii_case(host)))
            {
                return Err("the request came from another origin".to_string());
            }
        }
        let presented = request
            .header(HEADER_NAME)
            .into_iter()
            .chain(form_token)
            .find(|value| !value.is_empty());
        match presented {
            Some(value) if self.matches(value) => Ok(()),
            Some(_) => Err("the request carries the wrong admin token".to_string()),
            None => Err(format!(
                "the request does not carry the admin token in the {HEADER_NAME} header or the \
                 form's {FORM_FIELD} field"
            )),
        }
    }

    /// The `Set-Cookie` value that lets later requests in without the
    /// parameter: `HttpOnly` so a script cannot read it, `SameSite=Strict`
    /// so no other site's link or form carries it.
    pub fn cookie_header(&self) -> String {
        format!(
            "{COOKIE_NAME}={}; HttpOnly; Path=/; SameSite=Strict",
            self.token
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate() -> Gate {
        Gate::new("s3cret".to_string()).unwrap()
    }

    #[test]
    fn a_hidden_origin_is_taken_only_with_same_origin_fetch_metadata() {
        let g = gate();
        let post = || {
            Request::get("/login")
                .with_header("Host", "127.0.0.1:1")
                .with_header("Origin", "null")
        };
        // What Chrome sends for a form on a `no-referrer` page.
        assert!(g
            .allows_write(
                &post().with_header("Sec-Fetch-Site", "same-origin"),
                Some("s3cret")
            )
            .is_ok());
        // `null` alone, or with any other site, is another origin.
        assert!(g.allows_write(&post(), Some("s3cret")).is_err());
        assert!(g
            .allows_write(
                &post().with_header("Sec-Fetch-Site", "none"),
                Some("s3cret")
            )
            .is_err());
        assert!(g
            .allows_write(
                &post().with_header("Sec-Fetch-Site", "cross-site"),
                Some("s3cret")
            )
            .is_err());
    }

    #[test]
    fn a_generated_token_is_long_random_and_url_safe() {
        let a = generate_token().unwrap();
        let b = generate_token().unwrap();
        assert_ne!(a, b);
        // 32 bytes, base64 without padding.
        assert_eq!(a.len(), 43);
        assert!(a
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'));
    }

    #[test]
    fn a_write_needs_the_token_where_only_its_maker_can_put_it() {
        let g = gate();
        let post = || Request::post("/login", &[]).with_header("Host", "127.0.0.1:8081");
        // The header (a script, htmx) or the form's hidden field (a page).
        assert_eq!(
            g.allows_write(&post().with_header("X-Admin-Token", "s3cret"), None),
            Ok(())
        );
        assert_eq!(g.allows_write(&post(), Some("s3cret")), Ok(()));
        // The cookie is what a browser sends by itself, for any site's
        // form: it is not looked at. Nor is `?t=`.
        let by_cookie = post().with_header("Cookie", "secantus-admin-token=s3cret");
        assert!(g.check(&by_cookie) == Verdict::Granted { set_cookie: false });
        assert!(g
            .allows_write(&by_cookie, None)
            .unwrap_err()
            .contains("does not carry"));
        assert!(g.allows_write(&by_cookie, Some("")).is_err());
        let by_query = Request::post("/login?t=s3cret", &[]);
        assert!(g.allows_write(&by_query, None).is_err());
        // A wrong token is not rescued by a right one elsewhere.
        assert!(g
            .allows_write(
                &post().with_header("X-Admin-Token", "wrong"),
                Some("s3cret")
            )
            .unwrap_err()
            .contains("wrong admin token"));
        assert!(g.allows_write(&by_cookie, Some("s3cre")).is_err());
    }

    #[test]
    fn a_write_from_another_site_is_refused_even_with_the_token() {
        let g = gate();
        let post = || {
            Request::post("/login", &[])
                .with_header("Host", "127.0.0.1:8081")
                .with_header("X-Admin-Token", "s3cret")
        };
        for site in ["same-origin", "none", "Same-Origin"] {
            assert_eq!(
                g.allows_write(&post().with_header("Sec-Fetch-Site", site), None),
                Ok(()),
                "{site}"
            );
        }
        for site in ["cross-site", "same-site", ""] {
            assert!(
                g.allows_write(&post().with_header("Sec-Fetch-Site", site), None)
                    .unwrap_err()
                    .contains("another site"),
                "{site}"
            );
        }
        assert_eq!(
            g.allows_write(&post().with_header("Origin", "http://127.0.0.1:8081"), None),
            Ok(())
        );
        for origin in [
            "http://evil.example",
            "http://127.0.0.1:9999",
            "http://127.0.0.1",
            "http://localhost:8081",
            "null",
            "",
            "127.0.0.1:8081",
        ] {
            assert!(
                g.allows_write(&post().with_header("Origin", origin), None)
                    .unwrap_err()
                    .contains("another origin"),
                "{origin}"
            );
        }
        // An origin with no Host to compare it with is not taken on trust.
        let no_host = Request::post("/login", &[])
            .with_header("X-Admin-Token", "s3cret")
            .with_header("Origin", "http://127.0.0.1:8081");
        assert!(g.allows_write(&no_host, None).is_err());
    }

    #[test]
    fn an_empty_token_is_refused() {
        assert!(Gate::new(String::new()).is_err());
    }

    #[test]
    fn each_carrier_admits_and_only_a_missing_cookie_is_set() {
        let g = gate();
        assert_eq!(
            g.check(&Request::get("/?t=s3cret")),
            Verdict::Granted { set_cookie: true }
        );
        assert_eq!(
            g.check(&Request::get("/db").with_header("x-admin-token", "s3cret")),
            Verdict::Granted { set_cookie: true }
        );
        assert_eq!(
            g.check(&Request::get("/db").with_header("Cookie", "a=b; secantus-admin-token=s3cret")),
            Verdict::Granted { set_cookie: false }
        );
    }

    #[test]
    fn no_token_a_wrong_one_and_a_prefix_are_denied() {
        let g = gate();
        assert_eq!(g.check(&Request::get("/")), Verdict::Denied);
        assert_eq!(g.check(&Request::get("/?t=wrong")), Verdict::Denied);
        assert_eq!(g.check(&Request::get("/?t=s3cre")), Verdict::Denied);
        assert_eq!(g.check(&Request::get("/?t=s3cretx")), Verdict::Denied);
        assert_eq!(g.check(&Request::get("/?t=")), Verdict::Denied);
        assert_eq!(
            g.check(&Request::get("/").with_header("Cookie", "secantus-admin-token=nope")),
            Verdict::Denied
        );
    }

    #[test]
    fn the_first_carrier_present_is_the_one_judged() {
        let g = gate();
        // A wrong parameter is not rescued by a right cookie...
        assert_eq!(
            g.check(
                &Request::get("/?t=wrong").with_header("Cookie", "secantus-admin-token=s3cret")
            ),
            Verdict::Denied
        );
        // ...and an empty one is no carrier at all.
        assert_eq!(
            g.check(&Request::get("/?t=").with_header("Cookie", "secantus-admin-token=s3cret")),
            Verdict::Granted { set_cookie: false }
        );
    }

    #[test]
    fn only_healthz_and_static_are_open() {
        let g = gate();
        assert_eq!(g.check(&Request::get("/healthz")), Verdict::Open);
        assert_eq!(
            g.check(&Request::get("/static/css/admin.css")),
            Verdict::Open
        );
        for path in [
            "/healthz/",
            "/healthzz",
            "/static",
            "/Static/css/admin.css",
            "//static/x",
            "/db/static/",
            "/%73tatic/css/admin.css",
        ] {
            assert_eq!(g.check(&Request::get(path)), Verdict::Denied, "{path}");
        }
    }

    #[test]
    fn the_cookie_is_http_only_and_same_site_strict() {
        assert_eq!(
            gate().cookie_header(),
            "secantus-admin-token=s3cret; HttpOnly; Path=/; SameSite=Strict"
        );
    }
}
