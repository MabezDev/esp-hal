//! GitHub REST API client.

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
// tame-index's reqwest is already in release builds with rustls. The crate's own `reqwest`
// dependency enables `native-tls-vendored`, which would add an OpenSSL build.
use tame_index::external::reqwest::{
    blocking::Client,
    header::{ACCEPT, USER_AGENT},
};

const API_URL: &str = "https://api.github.com";

pub struct GitHub {
    client: Client,
    token: Option<String>,
}

impl GitHub {
    /// Authenticates with `GITHUB_TOKEN` or `GH_TOKEN`, whichever is set first. Without either,
    /// requests are anonymous and limited to 60 per hour per IP.
    pub fn from_env() -> Result<Self> {
        let token = ["GITHUB_TOKEN", "GH_TOKEN"]
            .into_iter()
            .find_map(|var| std::env::var(var).ok().filter(|token| !token.is_empty()));
        if token.is_none() {
            log::warn!(
                "Neither GITHUB_TOKEN nor GH_TOKEN is set; using the GitHub API anonymously"
            );
        }

        let client = Client::builder()
            .build()
            .context("Failed to build the GitHub API client")?;
        Ok(Self { client, token })
    }

    pub fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = format!("{API_URL}/{path}");
        let mut request = self
            .client
            .get(&url)
            .header(ACCEPT, "application/vnd.github+json")
            .header(USER_AGENT, "esp-devtool")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }

        let response = request
            .send()
            .with_context(|| format!("GET {url} failed"))?;
        let status = response.status();
        let body = response
            .text()
            .with_context(|| format!("Failed to read the response from GET {url}"))?;
        if !status.is_success() {
            bail!("GET {url} returned {status}: {body}");
        }

        serde_json::from_str(&body).with_context(|| format!("Failed to parse GET {url}"))
    }
}
