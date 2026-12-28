//! The S3 protocol, as much of it as a volume needs: signed requests
//! (Signature Version 4) for PUT with `If-None-Match`, GET with a range, LIST
//! and DELETE. Works against anything that speaks it: Amazon S3, Cloudflare
//! R2, MinIO.

use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::store::{Created, ObjectStore};

#[derive(Clone)]
pub struct S3Config {
    /// `https://s3.eu-west-1.amazonaws.com`, or another service's address.
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    /// Put before every key; empty, or ending in `/`.
    pub prefix: String,
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "S3Config({}/{}/{})",
            self.endpoint, self.bucket, self.prefix
        )
    }
}

impl S3Config {
    /// `s3://bucket/prefix`, with the endpoint, region and keys from the
    /// environment variables every S3 tool reads (`AWS_ENDPOINT_URL`,
    /// `AWS_REGION`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
    /// `AWS_SESSION_TOKEN`).
    pub fn from_url(url: &str) -> Result<S3Config> {
        let rest = url
            .strip_prefix("s3://")
            .ok_or_else(|| Error::Store(format!("{url} is not an s3:// address")))?;
        let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let need = |name: &str| var(name).ok_or_else(|| Error::Store(format!("{name} is not set")));
        let region = var("AWS_REGION").unwrap_or_else(|| "us-east-1".to_string());
        let prefix = prefix.trim_matches('/');
        Ok(S3Config {
            endpoint: var("AWS_ENDPOINT_URL")
                .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com")),
            region,
            bucket: bucket.to_string(),
            prefix: if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}/")
            },
            access_key: need("AWS_ACCESS_KEY_ID")?,
            secret_key: need("AWS_SECRET_ACCESS_KEY")?,
            session_token: var("AWS_SESSION_TOKEN"),
        })
    }
}

pub struct S3Store {
    config: S3Config,
    host: String,
    agent: ureq::Agent,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn mac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// Percent-encode as Signature Version 4 wants it.
fn encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `(YYYYMMDD, YYYYMMDDTHHMMSSZ)` for a time in seconds since 1970.
fn amz_date(secs: u64) -> (String, String) {
    let days = (secs / 86400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let date = format!("{year:04}{month:02}{day:02}");
    let (h, m, s) = (secs / 3600 % 24, secs / 60 % 60, secs % 60);
    let time = format!("{date}T{h:02}{m:02}{s:02}Z");
    (date, time)
}

struct Answer {
    status: u16,
    body: Vec<u8>,
}

impl S3Store {
    pub fn new(config: S3Config) -> Result<S3Store> {
        let host = config
            .endpoint
            .split_once("://")
            .map(|(_, h)| h.trim_end_matches('/').to_string())
            .ok_or_else(|| Error::Store(format!("{} is not an address", config.endpoint)))?;
        Ok(S3Store {
            host,
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(5))
                .timeout_read(Duration::from_secs(30))
                .timeout_write(Duration::from_secs(30))
                .max_idle_connections_per_host(64)
                .build(),
            config,
        })
    }

    /// `query` must be in order of name.
    fn send(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        extra: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Answer> {
        let c = &self.config;
        let path = format!(
            "/{}/{}",
            encode(&c.bucket, false),
            if key.is_empty() {
                String::new()
            } else {
                encode(&format!("{}{key}", c.prefix), true)
            }
        );
        let query: Vec<String> = query
            .iter()
            .map(|(k, v)| format!("{}={}", encode(k, false), encode(v, false)))
            .collect();
        let query = query.join("&");
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let (date, time) = amz_date(secs);
        let hash = hex(&Sha256::digest(body.unwrap_or_default()));
        let mut headers: Vec<(String, String)> = vec![
            ("host".into(), self.host.clone()),
            ("x-amz-content-sha256".into(), hash.clone()),
            ("x-amz-date".into(), time.clone()),
        ];
        if let Some(token) = &c.session_token {
            headers.push(("x-amz-security-token".into(), token.clone()));
        }
        headers.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        headers.sort();
        let canonical: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let names: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
        let names = names.join(";");
        let request = format!("{method}\n{path}\n{query}\n{canonical}\n{names}\n{hash}");
        let scope = format!("{date}/{}/s3/aws4_request", c.region);
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{time}\n{scope}\n{}",
            hex(&Sha256::digest(request.as_bytes()))
        );
        let key = [&c.region, "s3", "aws4_request"].iter().fold(
            mac(format!("AWS4{}", c.secret_key).as_bytes(), &date),
            |k, part| mac(&k, part),
        );
        let signature = hex(&mac(&key, &to_sign));
        let url = format!(
            "{}{path}{}{query}",
            c.endpoint.trim_end_matches('/'),
            if query.is_empty() { "" } else { "?" }
        );
        let mut call = self.agent.request(method, &url).set(
            "authorization",
            &format!(
                "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={signature}",
                c.access_key
            ),
        );
        for (k, v) in headers.iter().filter(|(k, _)| k != "host") {
            call = call.set(k, v);
        }
        let answer = match body {
            Some(bytes) => call.send_bytes(bytes),
            None => call.call(),
        };
        let answer = match answer {
            Ok(r) | Err(ureq::Error::Status(_, r)) => r,
            Err(e) => return Err(Error::Store(format!("{method} {path}: {e}"))),
        };
        let status = answer.status();
        let mut out = Vec::new();
        answer
            .into_reader()
            .read_to_end(&mut out)
            .map_err(|e| Error::Store(format!("{method} {path}: {e}")))?;
        Ok(Answer { status, body: out })
    }
}

fn refused(what: &str, answer: &Answer) -> Error {
    let text = String::from_utf8_lossy(&answer.body);
    let text: String = text.chars().take(300).collect();
    Error::Store(format!("{what}: HTTP {}: {text}", answer.status))
}

/// The text inside each `<tag>` of a listing. S3 escapes nothing this crate
/// puts in a key.
fn tagged<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(at) = rest.find(&open) {
        rest = &rest[at + open.len()..];
        let Some(end) = rest.find(&close) else { break };
        out.push(&rest[..end]);
        rest = &rest[end..];
    }
    out
}

impl ObjectStore for S3Store {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        let answer = self.send("PUT", key, &[], &[("if-none-match", "*")], Some(data))?;
        match answer.status {
            200 => Ok(Created::Yes),
            412 => Ok(Created::Exists),
            // 409: another conditional write of the same key is in progress.
            // The caller asks again and learns which one won.
            _ => Err(refused(key, &answer)),
        }
    }

    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        let answer = self.send("PUT", key, &[], &[], Some(data))?;
        match answer.status {
            200 => Ok(()),
            _ => Err(refused(key, &answer)),
        }
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let answer = self.send("GET", key, &[], &[], None)?;
        match answer.status {
            200 => Ok(Some(answer.body)),
            404 => Ok(None),
            _ => Err(refused(key, &answer)),
        }
    }

    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let range = format!("bytes={offset}-{}", offset + len as u64 - 1);
        let answer = self.send("GET", key, &[], &[("range", &range)], None)?;
        match answer.status {
            200 | 206 => Ok(answer.body),
            // Past the object's end.
            416 => Ok(Vec::new()),
            404 => Err(Error::NotFound(format!("object {key}"))),
            _ => Err(refused(key, &answer)),
        }
    }

    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        let base = &self.config.prefix;
        let mut out: Vec<String> = Vec::new();
        let mut after = after.map(|a| format!("{base}{a}"));
        while out.len() < limit {
            let max = (limit - out.len()).min(1000).to_string();
            let full = format!("{base}{prefix}");
            let mut query = vec![("list-type", "2"), ("max-keys", max.as_str())];
            query.push(("prefix", full.as_str()));
            if let Some(a) = &after {
                query.push(("start-after", a.as_str()));
            }
            let answer = self.send("GET", "", &query, &[], None)?;
            if answer.status != 200 {
                return Err(refused(prefix, &answer));
            }
            let xml = String::from_utf8_lossy(&answer.body);
            let keys = tagged(&xml, "Key");
            after = keys.last().map(|k| k.to_string());
            out.extend(
                keys.iter()
                    .map(|k| k.strip_prefix(base.as_str()).unwrap_or(k).to_string()),
            );
            if tagged(&xml, "IsTruncated") != ["true"] || keys.is_empty() {
                break;
            }
        }
        Ok(out)
    }

    fn delete(&self, key: &str) -> Result<()> {
        let answer = self.send("DELETE", key, &[], &[], None)?;
        match answer.status {
            200 | 204 | 404 => Ok(()),
            _ => Err(refused(key, &answer)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_utc_calendar_dates() {
        assert_eq!(amz_date(0).1, "19700101T000000Z");
        assert_eq!(amz_date(1_709_210_096).1, "20240229T123456Z");
        assert_eq!(amz_date(1_798_761_599).1, "20261231T235959Z");
    }
}
