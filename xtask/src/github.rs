//! Minimal blocking client for the GitHub REST API.
//!
//! When `GITHUB_TOKEN` is set it is sent with every request. Without it, reads
//! of public data are made unauthenticated; writes fail before any request.

use anyhow::{Context, Result, bail};
use reqwest::{
    Method,
    StatusCode,
    blocking::{Client, RequestBuilder, Response},
    header::{self, HeaderMap, HeaderValue},
};
use serde::{Serialize, de::DeserializeOwned};

const API_URL: &str = "https://api.github.com";

/// The environment variable the GitHub token is read from.
pub const TOKEN_VAR: &str = "GITHUB_TOKEN";

/// The GitHub token from the environment, if one is set and non-empty.
pub fn token() -> Option<String> {
    std::env::var(TOKEN_VAR)
        .ok()
        .filter(|t| !t.trim().is_empty())
}

pub struct GitHub {
    client: Client,
    authenticated: bool,
}

impl GitHub {
    /// A client that authenticates with `GITHUB_TOKEN` when it is set.
    pub fn new() -> Result<Self> {
        let token = token();

        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            "X-GitHub-Api-Version",
            HeaderValue::from_static("2022-11-28"),
        );
        if let Some(token) = &token {
            let mut value = HeaderValue::from_str(&format!("Bearer {}", token.trim()))
                .with_context(|| format!("`{TOKEN_VAR}` is not a valid HTTP header value"))?;
            value.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, value);
        }

        let client = Client::builder()
            .user_agent("esp-hal-xtask")
            .default_headers(headers)
            .build()
            .context("Failed to build the GitHub API client")?;

        Ok(Self {
            client,
            authenticated: token.is_some(),
        })
    }

    /// Fail unless `GITHUB_TOKEN` is set, naming `action` in the error.
    pub fn require_token(&self, action: &str) -> Result<()> {
        if !self.authenticated {
            bail!("{action} needs a GitHub token: set `{TOKEN_VAR}`");
        }
        Ok(())
    }

    /// `GET` an API path (e.g. `/repos/{owner}/{repo}/pulls/1`) and decode the JSON response.
    pub fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        let response = self.send(self.request(Method::GET, path).query(query))?;
        decode(response, path)
    }

    /// `GET` every page of a list endpoint, following the `Link: rel="next"` header.
    pub fn get_all<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Vec<T>> {
        let mut items = Vec::new();
        let mut response = self.send(
            self.request(Method::GET, path)
                .query(query)
                .query(&[("per_page", "100")]),
        )?;
        loop {
            let next = next_page_url(response.headers());
            items.extend(decode::<Vec<T>>(response, path)?);
            let Some(next) = next else {
                return Ok(items);
            };
            response = self.send(self.client.get(&next))?;
        }
    }

    /// `GET` an absolute URL and return the raw response body.
    pub fn download(&self, url: &str, accept: &'static str) -> Result<Vec<u8>> {
        let response = self.send(
            self.client
                .get(url)
                .header(header::ACCEPT, HeaderValue::from_static(accept)),
        )?;
        Ok(response
            .bytes()
            .with_context(|| format!("Failed to read the response from {url}"))?
            .to_vec())
    }

    /// Send a JSON body to an API path and return the response, whatever its status, so callers
    /// can react to specific failures. Fails without a request when no token is set.
    pub fn send_json<B: Serialize + ?Sized>(
        &self,
        method: Method,
        path: &str,
        body: &B,
    ) -> Result<Response> {
        self.require_token(&format!("`{method} {path}`"))?;
        self.request(method.clone(), path)
            .json(body)
            .send()
            .with_context(|| format!("`{method} {path}` request failed"))
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client.request(method, format!("{API_URL}{path}"))
    }

    fn send(&self, request: RequestBuilder) -> Result<Response> {
        let response = request.send().context("GitHub API request failed")?;
        if response.status().is_success() {
            return Ok(response);
        }
        let url = response.url().to_string();
        let status = response.status();
        let mut message = error_message(response);
        if !self.authenticated
            && matches!(
                status,
                StatusCode::UNAUTHORIZED
                    | StatusCode::FORBIDDEN
                    | StatusCode::NOT_FOUND
                    | StatusCode::TOO_MANY_REQUESTS
            )
        {
            message.push_str(&format!(
                " (`{TOKEN_VAR}` is not set; unauthenticated requests are rate-limited and \
                 cannot see private data)"
            ));
        }
        bail!("GET {url} returned {status}: {message}")
    }
}

/// `response` when it succeeded, otherwise an error starting with `what`.
pub fn ensure_success(response: Response, what: &str) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    bail!("{what}: {status}: {}", error_message(response))
}

/// The human-readable error from a failed GitHub API response.
pub fn error_message(response: Response) -> String {
    let text = response.text().unwrap_or_default();
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .map(|value| {
            let mut message = value["message"].as_str().unwrap_or_default().to_string();
            let details = value["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| e["message"].as_str().or_else(|| e["code"].as_str()))
                .collect::<Vec<_>>();
            if !details.is_empty() {
                message.push_str(&format!(" ({})", details.join("; ")));
            }
            message
        })
        .filter(|message| !message.is_empty())
        .unwrap_or(text)
}

fn decode<T: DeserializeOwned>(response: Response, path: &str) -> Result<T> {
    response
        .json()
        .with_context(|| format!("Failed to parse the GitHub API response for `{path}`"))
}

/// The `rel="next"` URL from a `Link` response header.
fn next_page_url(headers: &HeaderMap) -> Option<String> {
    let link = headers.get(header::LINK)?.to_str().ok()?;
    parse_next_link(link)
}

fn parse_next_link(link: &str) -> Option<String> {
    link.split(',').find_map(|part| {
        let (url, params) = part.split_once(';')?;
        params
            .split(';')
            .any(|p| p.trim() == r#"rel="next""#)
            .then(|| {
                url.trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .to_string()
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_link() {
        let link = r#"<https://api.github.com/repositories/1/pulls/2/files?per_page=100&page=2>; rel="next", <https://api.github.com/repositories/1/pulls/2/files?per_page=100&page=3>; rel="last""#;
        assert_eq!(
            parse_next_link(link).as_deref(),
            Some("https://api.github.com/repositories/1/pulls/2/files?per_page=100&page=2")
        );

        let last = r#"<https://api.github.com/x?page=1>; rel="prev", <https://api.github.com/x?page=1>; rel="first""#;
        assert_eq!(parse_next_link(last), None);
    }
}
