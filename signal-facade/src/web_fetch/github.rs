//! Only structured repository coordinates can initiate an archive fetch.
use super::*;
use desk_agent_protocol::ai_agent::skill::GitHubSkillFetchRequest;
use url::Url;

fn coordinates(request: &GitHubSkillFetchRequest) -> Result<(Url, String), AgentError> {
    let owner = &request.owner;
    let repo = &request.repo;
    let reference = request.git_ref.as_deref().unwrap_or("HEAD");
    let valid_path = |s: &str| {
        s.len() <= 512
            && !s.contains("..")
            && s.split('/').all(|part| {
                !part.is_empty()
                    && part != "."
                    && part
                        .chars()
                        .all(|c| c.is_alphanumeric() || "-_.".contains(c))
            })
    };
    if !(1..=39).contains(&owner.len())
        || !owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || !(1..=100).contains(&repo.len())
        || matches!(repo.as_str(), "." | "..")
        || !repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        || !valid_path(reference)
        || request
            .subdir
            .as_deref()
            .is_some_and(|dir| !valid_path(dir))
    {
        return Err(invalid("Invalid repository coordinates"));
    }
    let url = Url::parse(&format!(
        "https://codeload.github.com/{owner}/{repo}/zip/{reference}"
    ))
    .map_err(|_| invalid("Invalid repository coordinates"))?;
    Ok((url, format!("{owner}/{repo}@{reference}")))
}

fn allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some(
                "codeload.github.com"
                    | "api.github.com"
                    | "objects.githubusercontent.com"
                    | "github.com"
            )
        )
}

async fn download(mut url: Url, limit: usize) -> Result<Vec<u8>, AgentError> {
    for _ in 0..=MAX_REDIRECTS {
        if !allowed(&url) {
            return Err(invalid("Unapproved repository redirect"));
        }
        let response = pinned_public_client(&url, true)
            .await?
            .get(url.clone())
            .header(reqwest::header::USER_AGENT, "lcxbox-agent-desk-skills/1")
            .send()
            .await
            .map_err(|_| transport("Repository download failed"))?;
        if response.status().is_redirection() {
            url = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|next| url.join(next).ok())
                .ok_or_else(|| invalid("Invalid repository redirect"))?;
            continue;
        }
        if !response.status().is_success() {
            return Err(invalid("Public repository or revision unavailable"));
        }
        if response.content_length().is_some_and(|n| n > limit as u64) {
            return Err(invalid("Repository archive too large"));
        }
        let body = read_body(response.bytes_stream(), limit).await?;
        if body.truncated {
            return Err(invalid("Repository archive too large"));
        }
        return Ok(body.bytes);
    }
    Err(invalid("Repository redirect limit exceeded"))
}

pub async fn fetch(
    request: &GitHubSkillFetchRequest,
    limit: usize,
) -> Result<(String, Vec<u8>), AgentError> {
    let (url, name) = coordinates(request)?;
    let bytes = tokio::time::timeout(
        Duration::from_secs(30),
        download(url, limit.min(10 * 1024 * 1024)),
    )
    .await
    .map_err(|_| transport("Repository download timed out"))??;
    Ok((name, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repository_and_redirects_are_restricted() {
        let mut req = GitHubSkillFetchRequest {
            owner: "a-b".into(),
            repo: "repo.git".into(),
            git_ref: None,
            subdir: None,
        };
        assert_eq!(
            coordinates(&req).unwrap().0.as_str(),
            "https://codeload.github.com/a-b/repo.git/zip/HEAD"
        );
        req.git_ref = Some("feature/new".into());
        assert!(allowed(&coordinates(&req).unwrap().0));
        for bad in ["..", "a/../b", "a?x", "%2e", "https://test", "x\n"] {
            req.git_ref = Some(bad.into());
            assert!(coordinates(&req).is_err());
        }
        req.git_ref = None;
        req.owner = "foo/bar".into();
        assert!(coordinates(&req).is_err());
        req.owner = "foo".into();
        req.repo = "..".into();
        assert!(coordinates(&req).is_err());
        for bad in [
            "http://github.com",
            "https://github.com.example.org",
            "https://github.com:444",
            "https://127.0.0.1",
            "https://x@github.com",
        ] {
            assert!(!allowed(&Url::parse(bad).unwrap()));
        }
    }
    #[tokio::test]
    async fn archive_limit_includes_all_chunks() {
        for (chunks, truncated) in [(2, false), (3, true)] {
            let body = read_body(
                futures_util::stream::iter(
                    (0..chunks).map(|_| Ok::<_, ()>(bytes::Bytes::from_static(b"ab"))),
                ),
                4,
            )
            .await
            .unwrap();
            assert_eq!(body.truncated, truncated);
            assert_eq!(body.bytes, b"abab");
        }
    }
}
