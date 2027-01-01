//! jm-headless: headless execution layer.
//!
//! Two engines behind one [`HeadlessEngine`] trait:
//!
//! - [`HttpEngine`] (current): plain HTTP fetch + HTML extraction
//!   (title / visible text / links / tables). No JavaScript runs,
//!   so JS-rendered pages extract poorly — that is the known limit
//!   of this slice, stated plainly rather than papered over.
//! - Obscura (planned, not linked): Rust headless browser with V8
//!   + CDP for JS-heavy pages. Evaluation (2026-12-31, clone at
//!   `d7f03a4`): Apache-2.0 and architecturally the right shape,
//!   but it is a git-only dependency that builds V8 from source
//!   (multi-minute first build, large binary growth) and is very
//!   young/fast-moving. Wiring it in now would make every daemon
//!   build pay that cost for the minority of crawl targets that
//!   need JS. Integration point: implement `HeadlessEngine` for an
//!   `ObscuraEngine` in this crate (same `JobRequest`/`JobResult`
//!   shapes, `kind: "crawl"` payload gains `"engine": "obscura"`),
//!   selected per job; the daemon's task engine does not change.
//!   Trigger to do it: a real crawl target that returns an empty
//!   shell without JS, or scheduled agent browsing becoming a
//!   product surface.
//!
//! SSRF policy for crawl jobs (enforced here, not just in the
//! daemon): the target host must be on the job's allowlist
//! (`allowed_hosts`, exact host or host:port — the daemon fills
//! this from the app manifest's `fetch_hosts` or, for master-token
//! jobs, the job declaration). Every resolved address is checked:
//! private / loopback / link-local / unspecified / multicast
//! addresses are refused unless the job explicitly sets
//! `allow_private: true` (the local-test-page escape hatch).
//! Redirects are followed manually (max 5) with the same checks
//! re-applied to each hop, so an allowlisted host cannot bounce
//! the crawler somewhere undeclared. Residual risk: DNS answers
//! can change between check and connect (rebinding TOCTOU);
//! closing that needs connecting to the validated address with
//! Host/SNI override, which the HTTP client does not expose yet.

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, ToSocketAddrs};
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobRequest {
    /// Owning project; results are written back to its isolated data.
    pub project: String,
    /// Job kind, e.g. "crawl", "worker".
    pub kind: String,
    pub payload: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobResult {
    pub ok: bool,
    pub output: serde_json::Value,
    pub log: Vec<String>,
}

#[derive(Debug)]
pub enum HeadlessError {
    /// Engine not wired in yet (pre-S4).
    NotImplemented,
    Engine(String),
}

impl std::fmt::Display for HeadlessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HeadlessError::NotImplemented => write!(f, "headless engine not implemented yet"),
            HeadlessError::Engine(msg) => write!(f, "headless engine error: {msg}"),
        }
    }
}

impl std::error::Error for HeadlessError {}

/// Synchronous job submission seam; the daemon runs this on its
/// task engine and persists results into the project database.
pub trait HeadlessEngine: Send + Sync {
    fn submit(&self, job: JobRequest) -> Result<JobResult, HeadlessError>;
}

/// Placeholder engine kept for interface tests.
pub struct StubEngine;

impl HeadlessEngine for StubEngine {
    fn submit(&self, job: JobRequest) -> Result<JobResult, HeadlessError> {
        if !jm_contracts::valid_project_id(&job.project) {
            return Err(HeadlessError::Engine("invalid project id".into()));
        }
        Err(HeadlessError::NotImplemented)
    }
}

// ---------------------------------------------------------------------------
// HttpEngine: fetch + extract, no JS
// ---------------------------------------------------------------------------

const MAX_REDIRECTS: usize = 5;
const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TEXT_CHARS: usize = 50_000;
const MAX_LINKS: usize = 500;
const MAX_TABLES: usize = 50;
const MAX_ROWS_PER_TABLE: usize = 500;

pub struct HttpEngine {
    pub timeout: Duration,
}

impl Default for HttpEngine {
    fn default() -> Self {
        HttpEngine {
            timeout: Duration::from_secs(10),
        }
    }
}

struct CrawlTarget {
    url: String,
    allowed_hosts: Vec<String>,
    allow_private: bool,
}

fn parse_target(payload: &serde_json::Value) -> Result<CrawlTarget, String> {
    let url = payload
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or("crawl params.url is required")?
        .trim()
        .to_string();
    let allowed_hosts = payload
        .get("allowed_hosts")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if allowed_hosts.is_empty() {
        return Err(
            "crawl target host is not allowlisted (manifest fetch_hosts or job allowed_hosts)"
                .into(),
        );
    }
    let allow_private = payload
        .get("allow_private")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(CrawlTarget {
        url,
        allowed_hosts,
        allow_private,
    })
}

/// Split an http(s) URL into (scheme, authority, host, port).
fn parse_url(url: &str) -> Result<(String, String, String, u16), String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("url must be http(s)://...: {url}"))?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("url scheme {scheme} not allowed"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if authority.is_empty() || authority.contains('@') {
        return Err("url authority missing or contains credentials".into());
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6 literal [::1]:8080
        let (ip, tail) = stripped
            .split_once(']')
            .ok_or_else(|| "malformed IPv6 authority".to_string())?;
        let port = tail
            .strip_prefix(':')
            .map(|p| p.parse::<u16>().map_err(|_| "bad port".to_string()))
            .transpose()?;
        (ip.to_ascii_lowercase(), port)
    } else if let Some((h, p)) = authority
        .rsplit_once(':')
        .filter(|(_, p)| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    {
        (
            h.to_ascii_lowercase(),
            Some(p.parse::<u16>().map_err(|_| "bad port".to_string())?),
        )
    } else {
        (authority.to_ascii_lowercase(), None)
    };
    let port = port.unwrap_or(if scheme == "https" { 443 } else { 80 });
    Ok((scheme, authority.to_ascii_lowercase(), host, port))
}

fn is_private_or_reserved(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                // CGNAT 100.64.0.0/10 and benchmarking 198.18.0.0/15
                || (v4.octets()[0] == 100 && (64..128).contains(&v4.octets()[1]))
                || (v4.octets()[0] == 198 && (18..20).contains(&v4.octets()[1]))
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unicast_link_local()
                || v6.is_unique_local()
                || v6
                    .to_ipv4_mapped()
                    .map(|v4| is_private_or_reserved(IpAddr::V4(v4)))
                    .unwrap_or(false)
        }
    }
}

/// Allowlist + SSRF check for one URL (initial target and every
/// redirect hop). Returns the parsed pieces on success.
fn check_target(
    url: &str,
    allowed_hosts: &[String],
    allow_private: bool,
) -> Result<(String, String, String, u16), String> {
    let (scheme, authority, host, port) = parse_url(url)?;
    let allowed = allowed_hosts.iter().any(|h| h == &host || h == &authority);
    if !allowed {
        return Err(format!(
            "crawl host {host} not in allowlist {allowed_hosts:?}"
        ));
    }
    // Resolve and vet every address the name points at.
    let addrs: Vec<IpAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![ip]
    } else {
        (host.as_str(), port)
            .to_socket_addrs()
            .map_err(|e| format!("cannot resolve {host}: {e}"))?
            .map(|a| a.ip())
            .collect()
    };
    if addrs.is_empty() {
        return Err(format!("cannot resolve {host}"));
    }
    if !allow_private {
        for ip in &addrs {
            if is_private_or_reserved(*ip) {
                return Err(format!(
                    "crawl target {host} resolves to private/reserved address {ip}; \
                     refused (set allow_private only for explicitly declared local targets)"
                ));
            }
        }
    }
    Ok((scheme, authority, host, port))
}

/// SSRF validation for a user-configured outbound URL (webhook
/// targets): same checks as crawl targets minus the allowlist —
/// the URL itself is the declaration, so what must be refused is
/// non-http(s) schemes, embedded credentials, and any resolved
/// private/loopback/link-local/metadata address unless the caller
/// explicitly opted into private targets (`allow_private`, which
/// the daemon only honours from its Console/master surface).
/// Callers re-run this before every delivery attempt so a DNS
/// change cannot quietly retarget a subscription inward; the
/// residual resolve-then-connect TOCTOU matches crawl's.
pub fn validate_outbound_url(url: &str, allow_private: bool) -> Result<(), String> {
    let (_, _, host, _) = parse_url(url)?;
    check_target(url, &[host], allow_private).map(|_| ())
}

/// Resolve a possibly-relative href against the page URL (enough
/// of RFC 3986 for link extraction).
fn resolve_href(base: &str, href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty()
        || href.starts_with('#')
        || href.starts_with("javascript:")
        || href.starts_with("mailto:")
        || href.starts_with("tel:")
        || href.starts_with("data:")
    {
        return None;
    }
    if href.starts_with("http://") || href.starts_with("https://") {
        return Some(href.to_string());
    }
    let (scheme, authority, _, _) = parse_url(base).ok()?;
    if let Some(rest) = href.strip_prefix("//") {
        return Some(format!("{scheme}://{rest}"));
    }
    if href.starts_with('/') {
        return Some(format!("{scheme}://{authority}{href}"));
    }
    // Relative to the base path's directory.
    let after_authority = base.split_once("://").map(|(_, rest)| rest).unwrap_or(base);
    let path = after_authority
        .split(['?', '#'])
        .next()
        .unwrap_or(after_authority);
    let path = path.strip_prefix(authority.as_str()).unwrap_or(path);
    let dir = match path.rfind('/') {
        Some(i) => &path[..=i],
        None => "/",
    };
    Some(format!("{scheme}://{authority}{dir}{href}"))
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let Some(end) = tail.find(';').filter(|e| *e <= 10) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse::<u32>().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Remove script/style/noscript blocks and comments, case-insensitive.
fn strip_non_content(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    while i < html.len() {
        let mut skipped = false;
        for tag in ["script", "style", "noscript", "svg"] {
            if lower[i..].starts_with(&format!("<{tag}")) {
                let close = format!("</{tag}>");
                i = match lower[i..].find(&close) {
                    Some(j) => i + j + close.len(),
                    None => html.len(),
                };
                skipped = true;
                break;
            }
        }
        if skipped {
            continue;
        }
        if lower[i..].starts_with("<!--") {
            i = match lower[i..].find("-->") {
                Some(j) => i + j + 3,
                None => html.len(),
            };
            continue;
        }
        // Advance one UTF-8 char.
        let ch_len = html[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        out.push_str(&html[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// Text content of an HTML fragment: tags become spaces, entities
/// decoded, whitespace collapsed per line.
fn fragment_text(fragment: &str) -> String {
    let mut out = String::with_capacity(fragment.len());
    let mut in_tag = false;
    for c in fragment.chars() {
        match c {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let decoded = decode_entities(&out);
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn extract_title(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    if let Some(start) = lower.find("<title") {
        if let Some(gt) = lower[start..].find('>') {
            let body_start = start + gt + 1;
            if let Some(end) = lower[body_start..].find("</title>") {
                return fragment_text(&html[body_start..body_start + end]);
            }
        }
    }
    String::new()
}

/// Extract {title, text, links, tables} from an HTML document.
/// Deliberately a small hand-rolled extractor (no DOM crate):
/// enough for static pages, tables and link lists.
pub fn extract_html(html: &str, base_url: &str) -> serde_json::Value {
    let cleaned = strip_non_content(html);
    let lower = cleaned.to_ascii_lowercase();
    let title = extract_title(&cleaned);

    // Links: <a ... href="...">text</a>
    let mut links = Vec::new();
    let mut i = 0;
    while links.len() < MAX_LINKS {
        let Some(rel) = lower[i..].find("<a ") else {
            break;
        };
        let tag_start = i + rel;
        let Some(gt) = lower[tag_start..].find('>') else {
            break;
        };
        let tag = &cleaned[tag_start..tag_start + gt];
        let tag_lower = tag.to_ascii_lowercase();
        let href = tag_lower.find("href=").and_then(|h| {
            let rest = &tag[h + 5..];
            let rest = rest.trim_start();
            if let Some(q) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') {
                rest[1..].find(q).map(|e| rest[1..1 + e].to_string())
            } else {
                Some(
                    rest.split([' ', '>'])
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                )
            }
        });
        let body_start = tag_start + gt + 1;
        let body_end = lower[body_start..]
            .find("</a>")
            .map(|e| body_start + e)
            .unwrap_or(body_start);
        if let Some(href) = href {
            if let Some(abs) = resolve_href(base_url, &decode_entities(&href)) {
                links.push(serde_json::json!({
                    "text": fragment_text(&cleaned[body_start..body_end]),
                    "href": abs,
                }));
            }
        }
        i = body_end.max(tag_start + gt + 1);
    }

    // Tables: <table> rows of <th>/<td> cell text.
    let mut tables = Vec::new();
    let mut i = 0;
    while tables.len() < MAX_TABLES {
        let Some(rel) = lower[i..].find("<table") else {
            break;
        };
        let start = i + rel;
        let end = lower[start..]
            .find("</table>")
            .map(|e| start + e)
            .unwrap_or(cleaned.len());
        let table_html = &cleaned[start..end];
        let table_lower = &lower[start..end];
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut r = 0;
        while rows.len() < MAX_ROWS_PER_TABLE {
            let Some(rel) = table_lower[r..].find("<tr") else {
                break;
            };
            let row_start = r + rel;
            let row_end = table_lower[row_start..]
                .find("</tr>")
                .map(|e| row_start + e)
                .unwrap_or(table_html.len());
            let row_html = &table_html[row_start..row_end];
            let row_lower = &table_lower[row_start..row_end];
            let mut cells = Vec::new();
            let mut c = 0;
            loop {
                let th = row_lower[c..].find("<th").map(|x| c + x);
                let td = row_lower[c..].find("<td").map(|x| c + x);
                let cell_start = match (th, td) {
                    (Some(a), Some(b)) => a.min(b),
                    (Some(a), None) => a,
                    (None, Some(b)) => b,
                    (None, None) => break,
                };
                let Some(gt) = row_lower[cell_start..].find('>') else {
                    break;
                };
                let body_start = cell_start + gt + 1;
                let close_th = row_lower[body_start..]
                    .find("</th>")
                    .map(|x| body_start + x);
                let close_td = row_lower[body_start..]
                    .find("</td>")
                    .map(|x| body_start + x);
                let body_end = match (close_th, close_td) {
                    (Some(a), Some(b)) => a.min(b),
                    (Some(a), None) => a,
                    (None, Some(b)) => b,
                    (None, None) => row_html.len(),
                };
                cells.push(fragment_text(&row_html[body_start..body_end]));
                c = body_end.max(body_start);
            }
            if !cells.is_empty() {
                rows.push(cells);
            }
            r = row_end.max(row_start + 3);
        }
        if !rows.is_empty() {
            tables.push(serde_json::json!({ "rows": rows }));
        }
        i = end.max(start + 6);
    }

    // Visible text: block-level tags become line breaks.
    let mut text_html = cleaned.clone();
    for tag in [
        "</p>", "</div>", "</li>", "</tr>", "</h1>", "</h2>", "</h3>", "</h4>", "<br>", "<br/>",
    ] {
        text_html = text_html.replace(tag, "\n");
        text_html = text_html.replace(&tag.to_ascii_uppercase(), "\n");
    }
    let mut text = String::new();
    for line in text_html.lines() {
        let line = fragment_text(line);
        if !line.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&line);
        }
        if text.chars().count() >= MAX_TEXT_CHARS {
            break;
        }
    }
    let text: String = text.chars().take(MAX_TEXT_CHARS).collect();

    serde_json::json!({
        "title": title,
        "text": text,
        "links": links,
        "tables": tables,
    })
}

impl HttpEngine {
    fn crawl(&self, payload: &serde_json::Value) -> Result<JobResult, HeadlessError> {
        let target = parse_target(payload).map_err(HeadlessError::Engine)?;
        let mut log = Vec::new();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(self.timeout))
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into();
        let mut url = target.url.clone();
        let mut hops = 0;
        let (status, content_type, body, final_url) = loop {
            check_target(&url, &target.allowed_hosts, target.allow_private)
                .map_err(HeadlessError::Engine)?;
            log.push(format!("GET {url}"));
            let mut resp = agent
                .get(&url)
                .header(
                    "User-Agent",
                    "jmspace-crawler/0.1 (+local app base task engine)",
                )
                .header("Accept", "text/html,application/xhtml+xml,text/plain")
                .call()
                .map_err(|e| HeadlessError::Engine(format!("fetch {url} failed: {e}")))?;
            let status = resp.status().as_u16();
            if [301, 302, 303, 307, 308].contains(&status) {
                let location = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                match location {
                    Some(loc) if hops < MAX_REDIRECTS => {
                        hops += 1;
                        url = resolve_href(&url, &loc).ok_or_else(|| {
                            HeadlessError::Engine(format!("bad redirect location {loc}"))
                        })?;
                        log.push(format!("redirect {status} -> {url}"));
                        continue;
                    }
                    _ => {
                        return Err(HeadlessError::Engine(format!(
                            "too many redirects (>{MAX_REDIRECTS}) or missing Location"
                        )));
                    }
                }
            }
            let content_type = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let body = resp
                .body_mut()
                .with_config()
                .limit(MAX_BODY_BYTES)
                .read_to_string()
                .map_err(|e| HeadlessError::Engine(format!("read body failed: {e}")))?;
            break (status, content_type, body, url.clone());
        };
        if !(200..300).contains(&status) {
            return Err(HeadlessError::Engine(format!(
                "crawl {final_url} returned HTTP {status}"
            )));
        }
        if !content_type.is_empty()
            && !content_type.contains("html")
            && !content_type.contains("text/plain")
            && !content_type.contains("xml")
        {
            return Err(HeadlessError::Engine(format!(
                "crawl {final_url} content-type {content_type} is not HTML/text"
            )));
        }
        let mut output = extract_html(&body, &final_url);
        if let Some(obj) = output.as_object_mut() {
            obj.insert("url".into(), serde_json::json!(target.url));
            obj.insert("final_url".into(), serde_json::json!(final_url));
            obj.insert("status".into(), serde_json::json!(status));
        }
        let links = output["links"].as_array().map(|a| a.len()).unwrap_or(0);
        let tables = output["tables"].as_array().map(|a| a.len()).unwrap_or(0);
        let rows: usize = output["tables"]
            .as_array()
            .map(|ts| {
                ts.iter()
                    .map(|t| t["rows"].as_array().map(|r| r.len()).unwrap_or(0))
                    .sum()
            })
            .unwrap_or(0);
        log.push(format!(
            "extracted title={:?} links={links} tables={tables} rows={rows} text_chars={}",
            output["title"].as_str().unwrap_or_default(),
            output["text"]
                .as_str()
                .map(|t| t.chars().count())
                .unwrap_or(0)
        ));
        Ok(JobResult {
            ok: true,
            output,
            log,
        })
    }
}

impl HeadlessEngine for HttpEngine {
    fn submit(&self, job: JobRequest) -> Result<JobResult, HeadlessError> {
        if !jm_contracts::valid_project_id(&job.project) {
            return Err(HeadlessError::Engine("invalid project id".into()));
        }
        match job.kind.as_str() {
            "crawl" => self.crawl(&job.payload),
            other => Err(HeadlessError::Engine(format!(
                "headless engine does not support job kind {other}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_reports_not_implemented() {
        let job = JobRequest {
            project: "demo".into(),
            kind: "crawl".into(),
            payload: serde_json::json!({ "url": "https://example.com" }),
        };
        assert!(matches!(
            StubEngine.submit(job),
            Err(HeadlessError::NotImplemented)
        ));
    }

    #[test]
    fn extraction_title_text_links_tables() {
        let html = r#"<html><head><title>示例 &amp; 页</title><style>.x{}</style></head>
        <body><script>alert(1)</script><h1>标题</h1><p>第一段</p>
        <a href="/a">链接A</a> <a href="https://other.example/x">外链</a>
        <a href="javascript:void(0)">坏链</a>
        <table><tr><th>名称</th><th>数量</th></tr>
        <tr><td>苹果</td><td>3</td></tr><tr><td>香蕉</td><td>5</td></tr></table>
        </body></html>"#;
        let out = extract_html(html, "http://127.0.0.1:9000/dir/page.html");
        assert_eq!(out["title"], "示例 & 页");
        assert!(out["text"].as_str().unwrap().contains("第一段"));
        assert!(!out["text"].as_str().unwrap().contains("alert"));
        let links = out["links"].as_array().unwrap();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0]["href"], "http://127.0.0.1:9000/a");
        assert_eq!(links[0]["text"], "链接A");
        let rows = out["tables"][0]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1], serde_json::json!(["苹果", "3"]));
    }

    #[test]
    fn ssrf_and_allowlist_checks() {
        // Not allowlisted at all.
        assert!(check_target("http://127.0.0.1:9000/", &[], true).is_err());
        // Allowlisted loopback but private not explicitly allowed.
        let allow = vec!["127.0.0.1".to_string()];
        let err = check_target("http://127.0.0.1:9000/", &allow, false).unwrap_err();
        assert!(err.contains("private"), "{err}");
        // Explicit local target: allowed.
        assert!(check_target("http://127.0.0.1:9000/", &allow, true).is_ok());
        // Cloud metadata address stays refused without allow_private
        // even if someone allowlists it.
        let meta = vec!["169.254.169.254".to_string()];
        assert!(check_target("http://169.254.169.254/latest/", &meta, false).is_err());
        // Credentials and non-http schemes refused.
        assert!(check_target("http://user@127.0.0.1/", &allow, true).is_err());
        assert!(check_target("file:///etc/passwd", &allow, true).is_err());
        // Host:port allowlist entries match exactly.
        let with_port = vec!["127.0.0.1:9000".to_string()];
        assert!(check_target("http://127.0.0.1:9000/", &with_port, true).is_ok());
        assert!(check_target("http://127.0.0.1:9001/", &with_port, true).is_err());
    }

    #[test]
    fn href_resolution() {
        assert_eq!(
            resolve_href("http://h.example/a/b.html", "c.html").unwrap(),
            "http://h.example/a/c.html"
        );
        assert_eq!(
            resolve_href("http://h.example/a/b.html", "//cdn.example/x").unwrap(),
            "http://cdn.example/x"
        );
        assert!(resolve_href("http://h.example/", "#frag").is_none());
        assert!(resolve_href("http://h.example/", "mailto:a@b.c").is_none());
    }
}
