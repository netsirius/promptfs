//! Opening the pull request, behind a trait so GitLab or Gitea can follow without touching the
//! Git layer. GitHub's REST API is the one implementation today.

use std::time::Duration;

use serde::Deserialize;
use thiserror::Error;

/// A branch already pushed, and what to call the pull request that proposes it.
#[derive(Debug, Clone, PartialEq)]
pub struct PullRequestDraft {
    pub head: String,
    pub base: String,
    pub title: String,
    pub body: String,
}

#[derive(Debug, Error)]
pub enum PullRequestError {
    #[error("cannot tell the GitHub repository from remote URL {0}")]
    UnknownRemote(String),
    #[error("set GITHUB_TOKEN or PROMPTFS_GIT_TOKEN to open a pull request")]
    NoToken,
    #[error("GitHub answered {status}: {message}")]
    Api { status: u16, message: String },
    #[error("GitHub request failed: {0}")]
    Http(String),
}

pub trait PullRequests {
    /// Opens the pull request, or finds the one already open for `head`, and returns its URL.
    fn open(&self, draft: &PullRequestDraft) -> Result<String, PullRequestError>;
}

/// `owner/repo` on a GitHub instance. `api` is `GITHUB_API_URL` when set, which GitHub Actions
/// sets on github.com and on Enterprise Server alike.
pub struct GitHub {
    pub api: String,
    pub owner: String,
    pub repo: String,
    token: String,
}

impl GitHub {
    const DEFAULT_API: &str = "https://api.github.com";
    const TIMEOUT: Duration = Duration::from_secs(30);

    /// From the remote's URL and the environment.
    pub fn from_remote_url(url: &str) -> Result<Self, PullRequestError> {
        let (owner, repo) =
            owner_and_repo(url).ok_or_else(|| PullRequestError::UnknownRemote(url.to_string()))?;
        let token = super::git::TOKEN_VARS
            .iter()
            .rev() // GITHUB_TOKEN first: the API wants a GitHub token even if git pushes with another.
            .find_map(|var| std::env::var(var).ok())
            .ok_or(PullRequestError::NoToken)?;
        let api = std::env::var("GITHUB_API_URL").unwrap_or_else(|_| Self::DEFAULT_API.into());
        Ok(Self {
            api,
            owner,
            repo,
            token,
        })
    }

    fn agent() -> ureq::Agent {
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .build();
        let config = ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .timeout_global(Some(Self::TIMEOUT))
            .build();
        ureq::Agent::new_with_config(config)
    }

    fn existing(
        &self,
        agent: &ureq::Agent,
        head: &str,
    ) -> Result<Option<String>, PullRequestError> {
        let url = format!("{}/repos/{}/{}/pulls", self.api, self.owner, self.repo);
        let mut response = agent
            .get(&url)
            .query("head", format!("{}:{head}", self.owner))
            .query("state", "open")
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "promptfs")
            .call()
            .map_err(|e| PullRequestError::Http(e.to_string()))?;
        let text = response
            .body_mut()
            .read_to_string()
            .map_err(|e| PullRequestError::Http(e.to_string()))?;
        let list: Vec<PullRequest> = serde_json::from_str(&text).unwrap_or_default();
        Ok(list.into_iter().next().map(|pr| pr.html_url))
    }
}

#[derive(Deserialize)]
struct PullRequest {
    html_url: String,
}

#[derive(Deserialize)]
struct ApiError {
    message: String,
}

impl PullRequests for GitHub {
    fn open(&self, draft: &PullRequestDraft) -> Result<String, PullRequestError> {
        let agent = Self::agent();
        let url = format!("{}/repos/{}/{}/pulls", self.api, self.owner, self.repo);
        let body = serde_json::json!({
            "title": draft.title,
            "head": draft.head,
            "base": draft.base,
            "body": draft.body,
        });
        let mut response = agent
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "promptfs")
            .header("Content-Type", "application/json")
            .send(body.to_string())
            .map_err(|e| PullRequestError::Http(e.to_string()))?;
        let status = response.status().as_u16();
        let text = response
            .body_mut()
            .read_to_string()
            .map_err(|e| PullRequestError::Http(e.to_string()))?;
        if status == 201 {
            let created: PullRequest =
                serde_json::from_str(&text).map_err(|e| PullRequestError::Http(e.to_string()))?;
            return Ok(created.html_url);
        }
        // 422 is also what GitHub answers when a pull request for this head is already open,
        // which a repeated alert produces. The forced push already updated it.
        if status == 422
            && let Some(url) = self.existing(&agent, &draft.head)?
        {
            return Ok(url);
        }
        let message = serde_json::from_str::<ApiError>(&text)
            .map(|e| e.message)
            .unwrap_or(text);
        Err(PullRequestError::Api { status, message })
    }
}

/// `owner` and `repo` from `https://host/owner/repo(.git)`, `ssh://git@host/owner/repo.git` or
/// the scp form `git@host:owner/repo.git`.
pub fn owner_and_repo(url: &str) -> Option<(String, String)> {
    let path = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        None => url.split_once(':')?.1,
    };
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    let (owner, repo) = path.rsplit_once('/')?;
    let owner = owner.rsplit('/').next()?;
    (!owner.is_empty() && !repo.is_empty()).then(|| (owner.to_string(), repo.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_and_repo_come_from_every_remote_url_form() {
        let expected = Some(("acme".to_string(), "prompts".to_string()));
        for url in [
            "https://github.com/acme/prompts.git",
            "https://github.com/acme/prompts",
            "https://x-access-token@github.com/acme/prompts/",
            "ssh://git@github.com/acme/prompts.git",
            "git@github.com:acme/prompts.git",
        ] {
            assert_eq!(owner_and_repo(url), expected, "{url}");
        }
        assert_eq!(owner_and_repo("/srv/git/prompts.git"), None);
    }
}
