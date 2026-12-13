use std::{path::Path, sync::mpsc::Sender, time::{Duration, Instant}};

use semver::Version;
use serde::{de::DeserializeOwned, Deserialize};

use crate::bundle::Manifest;
use crate::*;

use super::{download_git_release_entry, UpdateSource};

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Deserialize)]
struct GithubRelease {
    name: Option<String>,
    prerelease: bool,
    published_at: Option<String>,
    assets: Vec<GithubReleaseAsset>,
}

#[derive(Deserialize)]
struct GithubReleaseAsset {
    url: Option<String>,
    browser_download_url: Option<String>,
    name: Option<String>,
}

impl GithubRelease {
    fn find_asset(&self, name: &str) -> Option<&GithubReleaseAsset> {
        self.assets.iter().find(|asset| asset.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name)))
    }
}

impl GithubReleaseAsset {
    fn download_urls(&self) -> impl Iterator<Item = (&str, bool)> {
        [(self.browser_download_url.as_deref(), false), (self.url.as_deref(), true)]
            .into_iter()
            .filter_map(|(url, api)| url.filter(|url| !url.is_empty()).map(|url| (url, api)))
    }
}

/// Retrieves available releases from a GitHub repository. Supports both github.com
/// and GitHub Enterprise instances.
#[derive(Clone)]
pub struct GithubSource {
    repo_url: url::Url,
    access_token: Option<String>,
    prerelease: bool,
}

impl GithubSource {
    /// Create a new GithubSource.
    /// - `repo_url`: The URL of the GitHub repository (e.g. "https://github.com/myuser/myrepo")
    /// - `access_token`: Optional GitHub access token. Without one, rate limited to 60 req/hr per IP.
    /// - `prerelease`: If true, pre-releases will also be searched/downloaded.
    pub fn new(repo_url: &str, access_token: Option<String>, prerelease: bool) -> GithubSource {
        let url = url::Url::parse(repo_url.trim_end_matches('/')).expect("Invalid GitHub repository URL");
        GithubSource {
            repo_url: url,
            access_token,
            prerelease,
        }
    }

    fn get_api_base_url(&self) -> String {
        let host = self.repo_url.host_str().unwrap_or("github.com");
        if host.eq_ignore_ascii_case("github.com") {
            "https://api.github.com/".to_string()
        } else {
            match self.repo_url.port() {
                Some(port) => format!("{}://{}:{}/api/v3/", self.repo_url.scheme(), host, port),
                None => format!("{}://{}/api/v3/", self.repo_url.scheme(), host),
            }
        }
    }

    fn get_http_options(&self, accept: &str) -> HttpOptions {
        let mut headers = vec![HttpHeader {
            Name: "Accept".to_string(),
            Value: accept.to_string(),
        }];
        if let Some(ref token) = self.access_token {
            headers.push(HttpHeader {
                Name: "Authorization".to_string(),
                Value: format!("Bearer {}", token),
            });
        }
        HttpOptions {
            Headers: headers,
            ..Default::default()
        }
    }

    fn get_asset_options(&self, api: bool) -> HttpOptions {
        if api {
            self.get_http_options("application/octet-stream")
        } else {
            HttpOptions::default()
        }
    }

    fn get_json<T: DeserializeOwned>(url: &str, mut options: HttpOptions, deadline: Instant) -> Result<T, Error> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = remaining.min(REQUEST_TIMEOUT).as_millis() as u64;
        if timeout_ms == 0 {
            return Err(Error::Other("GitHub update metadata request deadline exceeded.".to_string()));
        }
        options.TimeoutMilliseconds = timeout_ms;
        let body = download::download_url_as_string(url, Some(&options))?;
        Ok(serde_json::from_str(&body)?)
    }

    fn get_releases(&self, deadline: Instant) -> Result<Vec<GithubRelease>, Error> {
        let url = format!("{}repos{}/releases", self.get_api_base_url(), self.repo_url.path());
        let options = self.get_http_options("application/vnd.github.v3+json");
        let mut releases: Vec<GithubRelease> = match Self::get_json(&format!("{}?per_page=15", url), options.clone(), deadline) {
            Ok(releases) => releases,
            Err(e) => {
                trace!("Failed to list GitHub releases: {}", e);
                // GitHub's latest endpoint omits betas, so retry the unpaginated URL for beta users.
                if self.prerelease {
                    Self::get_json(&url, options, deadline)?
                } else {
                    vec![Self::get_json(&format!("{}/latest", url), options, deadline)?]
                }
            }
        };
        if !self.prerelease {
            releases.retain(|r| !r.prerelease);
        }
        releases.sort_by(|a, b| b.published_at.cmp(&a.published_at));
        releases.truncate(10);
        Ok(releases)
    }

    fn read_feed(&self, asset: &GithubReleaseAsset, app: &Manifest, deadline: Instant, require_full: bool) -> Result<VelopackAssetFeed, Error> {
        let mut error = Error::Other("Could not find a valid GitHub release feed URL.".to_string());
        for (url, api) in asset.download_urls() {
            match Self::get_json::<VelopackAssetFeed>(url, self.get_asset_options(api), deadline) {
                Ok(mut feed) => {
                    // Both full packages and deltas are written under the local package directory.
                    feed.Assets.retain(|a| {
                        let (digest, len) = if a.SHA256.is_empty() { (&a.SHA1, 40) } else { (&a.SHA256, 64) };
                        a.PackageId.eq_ignore_ascii_case(&app.id) && !a.PackageId.is_empty()
                            && Version::parse(&a.Version).is_ok() && a.Size > 0
                            && a.FileName.ends_with(".nupkg") && !a.FileName.contains(['/', '\\', ':', '\0'])
                            && digest.len() == len && digest.bytes().all(|b| b.is_ascii_hexdigit())
                    });
                    if !require_full || feed.Assets.iter().any(|a| a.Type.eq_ignore_ascii_case("Full")) {
                        return Ok(feed);
                    }
                    error = Error::Other("Newest GitHub release feed has no valid full package.".to_string());
                }
                Err(e) => error = e,
            }
        }
        Err(error)
    }
}

impl UpdateSource for GithubSource {
    fn get_release_feed(&self, channel: &str, app: &Manifest, _staged_user_id: &str) -> Result<VelopackAssetFeed, Error> {
        let deadline = Instant::now() + CHECK_TIMEOUT;
        let releases = self.get_releases(deadline)?;
        let file_name = format!("releases.{}.json", channel);
        // A release may be visible before its feed. Let the app check tags instead of reporting an old version.
        let Some(latest) = releases.first().and_then(|r| r.find_asset(&file_name)) else {
            return Ok(VelopackAssetFeed::default());
        };
        let mut feed = self.read_feed(latest, app, deadline, true)?;
        for release in releases.iter().skip(1) {
            let Some(asset) = release.find_asset(&file_name) else { continue };
            if Instant::now() >= deadline {
                break;
            }
            match self.read_feed(asset, app, deadline, false) {
                Ok(older) => feed.Assets.extend(older.Assets),
                Err(e) => trace!("Skipping GitHub release feed '{}': {}", release.name.as_deref().unwrap_or("unknown"), e),
            }
        }
        Ok(feed)
    }

    fn download_release_entry(&self, asset: &VelopackAsset, local_file: &Path, progress_sender: Option<Sender<i16>>) -> Result<(), Error> {
        let releases = self.get_releases(Instant::now() + CHECK_TIMEOUT)?;
        let release_asset = releases.iter().find_map(|release| release.find_asset(&asset.FileName)).ok_or_else(|| {
            Error::Other(format!("Could not find asset '{}' in any GitHub release.", asset.FileName))
        })?;
        let mut error = Error::Other(format!("Could not find a valid URL for GitHub release asset '{}'.", asset.FileName));
        for (url, api) in release_asset.download_urls() {
            match download_git_release_entry(url, &self.get_asset_options(api), local_file, progress_sender.clone()) {
                Ok(()) => return Ok(()),
                Err(e) => error = e,
            }
        }
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::{BufRead, BufReader, Write}, net::TcpListener, thread};

    const FULL_FEED: &str = r#"{"Assets":[{"PackageId":"app","Version":"1.0.0","Type":"Full","FileName":"app-1.0.0-full.nupkg","Size":1,"SHA1":"0000000000000000000000000000000000000000"}]}"#;
    fn app() -> Manifest { Manifest { id: "app".into(), ..Manifest::default() } }
    const LIST_PATH: &str = "/api/v3/repos/owner/repo/releases?per_page=15";

    fn source_with_responses<const N: usize>(responses: [(&'static str, &'static str, &'static str); N]) -> GithubSource {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let source = GithubSource::new(&format!("{}/owner/repo", origin), None, false);
        thread::spawn(move || {
            for (path, status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line.split_whitespace().nth(1), Some(path));
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let body = body.replace("{origin}", &origin);
                write!(stream, "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", status, body.len(), body).unwrap();
            }
        });
        source
    }

    #[test]
    fn beta_fallback_keeps_prereleases_visible() {
        let mut source = source_with_responses([
            (LIST_PATH, "504 Gateway Timeout", ""),
            ("/api/v3/repos/owner/repo/releases", "200 OK", r#"[{"prerelease":true,"assets":[]}]"#),
        ]);
        source.prerelease = true;
        let releases = source.get_releases(Instant::now() + CHECK_TIMEOUT).unwrap();
        assert!(releases[0].prerelease);
    }

    #[test]
    fn falls_back_to_latest_release_and_api_asset() {
        let source = source_with_responses([
            (LIST_PATH, "504 Gateway Timeout", ""),
            ("/api/v3/repos/owner/repo/releases/latest", "200 OK", r#"{"prerelease":false,"assets":[{"name":"releases.win.json","browser_download_url":"{origin}/public","url":"{origin}/api-asset"}]}"#),
            ("/public", "200 OK", "invalid JSON"),
            ("/api-asset", "200 OK", FULL_FEED),
        ]);
        let feed = source.get_release_feed("win", &app(), "").unwrap();
        assert_eq!(feed.Assets[0].Version, "1.0.0");
    }

    #[test]
    fn missing_newest_feed_must_not_report_an_old_version() {
        let source = source_with_responses([
            (LIST_PATH, "200 OK", r#"[
                {"prerelease":false,"assets":[]},
                {"prerelease":false,"assets":[{"name":"releases.win.json","url":"{origin}/old"}]}
            ]"#),
            ("/old", "200 OK", FULL_FEED),
        ]);
        assert!(source.get_release_feed("win", &app(), "").unwrap().Assets.is_empty());
    }

    #[test]
    fn incomplete_package_does_not_count_as_an_update() {
        let source = source_with_responses([
            (LIST_PATH, "200 OK", r#"[{"prerelease":false,"assets":[{"name":"releases.win.json","url":"{origin}/bad"}]}]"#),
            ("/bad", "200 OK", r#"{"Assets":[{"Version":"1.0.0","Type":"Full"}]}"#),
        ]);
        assert!(source.get_release_feed("win", &app(), "").is_err());
    }

    #[test]
    fn invalid_newest_channel_feed_cannot_be_replaced_with_history() {
        let source = source_with_responses([
            (LIST_PATH, "200 OK", r#"[
                {"prerelease":false,"published_at":"2026-01-01T00:00:00Z","assets":[{"name":"releases.win.json","browser_download_url":"{origin}/old"}]},
                {"prerelease":false,"published_at":"2026-01-02T00:00:00Z","assets":[{"name":"releases.win.json","browser_download_url":"{origin}/new"}]}
            ]"#),
            ("/new", "200 OK", "{}"),
            ("/old", "200 OK", FULL_FEED),
        ]);
        let error = source.get_release_feed("win", &app(), "").unwrap_err();
        assert!(error.to_string().contains("has no valid full package"));
        let old_url = source.repo_url.join("/old").unwrap();
        let old_feed: VelopackAssetFeed = GithubSource::get_json(old_url.as_str(), HttpOptions::default(), Instant::now() + REQUEST_TIMEOUT).unwrap();
        assert_eq!(old_feed.Assets[0].Version, "1.0.0");
    }
}
