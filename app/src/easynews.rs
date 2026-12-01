use reqwest::Response;
use reqwest::header::{HeaderMap, HeaderValue, RANGE, USER_AGENT};

use crate::models::{SearchResponse, TicketFile};

const SEARCH_URL: &str = "https://members.easynews.com/2.0/search/solr-search/advanced";
/// Fixed per-file download base (farm `auto`, port `443`); stable independent of any search session.
const DOWNLOAD_BASE: &str = "https://members.easynews.com/dl/auto/443";
const USER_AGENT_VALUE: &str = concat!("easynews-nzb/", env!("CARGO_PKG_VERSION"));
/// Total budget for one Easynews search call. Prowlarr gives an indexer 100s per request and a
/// TV episode search can make two Easynews calls, so each must finish well inside half of that.
/// Found live: with no timeout, an occasional Easynews call that never answered held the request
/// open until Prowlarr gave up, and enough of those made Sonarr disable the indexer.
const SEARCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);

/// Mask every `sig=` query value in `s`. reqwest errors embed the full request URL, and a
/// download URL carries the file's signed `sig`, so any error text headed for a log line, a
/// stored `fail_message` (served to SABnzbd clients) or the web UI goes through this first.
pub fn redact_sig(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("sig=") {
        let value_start = i + "sig=".len();
        out.push_str(&rest[..value_start]);
        out.push_str("REDACTED");
        let value_len = rest[value_start..]
            .find(|c: char| c == '&' || c == ')' || c.is_whitespace())
            .unwrap_or(rest.len() - value_start);
        rest = &rest[value_start + value_len..];
    }
    out.push_str(rest);
    out
}

pub struct EasynewsClient {
    http: reqwest::Client,
    username: String,
    password: String,
}

impl EasynewsClient {
    pub fn new(http: reqwest::Client, username: String, password: String) -> Self {
        EasynewsClient {
            http,
            username,
            password,
        }
    }

    pub async fn search(
        &self,
        query: &str,
        types: &[&str],
        page: u32,
        per_page: u32,
    ) -> anyhow::Result<SearchResponse> {
        let mut req = self
            .http
            .get(SEARCH_URL)
            .basic_auth(&self.username, Some(&self.password))
            .header(USER_AGENT, USER_AGENT_VALUE)
            .timeout(SEARCH_TIMEOUT)
            .query(&[
                ("gps", query),
                ("sb", "1"),
                ("st", "adv"),
                ("sS", "0"),
                ("pby", &per_page.to_string()),
                ("pno", &page.to_string()),
            ]);
        for t in types {
            req = req.query(&[("fty[]", *t)]);
        }
        let resp = req.send().await?.error_for_status()?;
        let body: serde_json::Value = resp.json().await?;
        SearchResponse::from_json(&body)
    }

    fn auth_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(USER_AGENT_VALUE));
        headers
    }

    /// Stream a ticket file, resuming from `start_at` bytes if given. Uses the per-file `sig`
    /// form, which does not depend on any search session.
    pub async fn download(&self, file: &TicketFile, start_at: u64) -> reqwest::Result<Response> {
        let url = format!(
            "{DOWNLOAD_BASE}/{hash}{ext}/{name}{ext}",
            hash = file.hash,
            ext = file.extension,
            name = urlencoding::encode(&file.file_name),
        );
        let mut req = self
            .http
            .get(&url)
            .basic_auth(&self.username, Some(&self.password))
            .headers(self.auth_headers())
            .query(&[("sig", &file.sig)]);
        if start_at > 0 {
            req = req.header(RANGE, format!("bytes={start_at}-"));
        }
        req.send().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_sig_masks_every_sig_value_and_keeps_the_rest() {
        assert_eq!(
            redact_sig("error sending request for url (https://x/dl/a.mkv?sig=eNo%7Cabc) done"),
            "error sending request for url (https://x/dl/a.mkv?sig=REDACTED) done"
        );
        assert_eq!(
            redact_sig("a?sig=one&b=2 c?sig=two"),
            "a?sig=REDACTED&b=2 c?sig=REDACTED"
        );
        assert_eq!(
            redact_sig("No such file or directory (os error 2)"),
            "No such file or directory (os error 2)"
        );
    }
}
