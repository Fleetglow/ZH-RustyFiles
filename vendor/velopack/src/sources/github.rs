use std::{path::Path, sync::mpsc::Sender, time::{Duration, Instant}};

use semver::Version;
use serde::{de::DeserializeOwned, Deserialize};

use crate::bundle::Manifest;
use crate::*;

use super::UpdateSource;

const CHECK_TIMEOUT: Duration = Duration::from_secs(18);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
const GITHUB_FEED_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
struct GithubRelease {
    name: Option<String>,
    prerelease: bool,
    published_at: Option<String>,
    created_at: Option<String>,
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
    gitee_mirror: Option<url::Url>,
    gitee: bool,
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
            gitee_mirror: None,
            gitee: false,
        }
    }

    /// Try a public Gitee mirror first, while still checking GitHub for newer packages.
    /// GitHub credentials are never forwarded to the mirror.
    pub fn with_gitee_mirror(mut self, repo_url: &str) -> Self {
        self.gitee_mirror = Some(url::Url::parse(repo_url.trim_end_matches('/')).expect("Invalid Gitee repository URL"));
        self
    }

    fn mirror_source(&self) -> Option<Self> {
        self.gitee_mirror.as_ref().map(|repo_url| Self {
            repo_url: repo_url.clone(),
            access_token: None,
            prerelease: self.prerelease,
            gitee_mirror: None,
            gitee: true,
        })
    }

    fn is_gitee(&self) -> bool {
        self.gitee
    }

    fn get_api_base_url(&self) -> String {
        let host = self.repo_url.host_str().unwrap_or("github.com");
        if self.is_gitee() {
            format!("{}/api/v5/", self.repo_url.origin().ascii_serialization())
        } else if host.eq_ignore_ascii_case("github.com") {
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

    fn get_json<T: DeserializeOwned>(url: &str, options: HttpOptions, deadline: Instant) -> Result<T, Error> {
        Self::get_json_before(url, options, deadline.min(Instant::now() + REQUEST_TIMEOUT))
    }

    fn get_json_before<T: DeserializeOwned>(url: &str, mut options: HttpOptions, deadline: Instant) -> Result<T, Error> {
        let timeout_ms = deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
        if timeout_ms == 0 {
            return Err(Error::Other("GitHub update metadata request deadline exceeded.".to_string()));
        }
        options.TimeoutMilliseconds = timeout_ms;
        let body = download::download_url_as_string(url, Some(&options))?;
        Ok(serde_json::from_str(&body)?)
    }

    fn get_releases(&self, deadline: Instant) -> Result<Vec<GithubRelease>, Error> {
        let url = format!("{}repos{}/releases", self.get_api_base_url(), self.repo_url.path());
        let options = self.get_http_options(if self.is_gitee() { "application/json" } else { "application/vnd.github.v3+json" });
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
        releases.sort_by(|a, b| {
            let date = |r: &GithubRelease| r.published_at.as_ref().or(r.created_at.as_ref()).cloned();
            date(b).cmp(&date(a))
        });
        releases.truncate(10);
        Ok(releases)
    }

    fn read_feed(&self, asset: &GithubReleaseAsset, app: &Manifest, deadline: Instant, require_full: bool) -> Result<VelopackAssetFeed, Error> {
        let mut error = Error::Other("Could not find a valid GitHub release feed URL.".to_string());
        for (url, api) in asset.download_urls() {
            let attempt_deadline = if require_full && !self.is_gitee() {
                // The latest GitHub feed follows a CDN redirect that can take longer than the API request.
                deadline.min(Instant::now() + GITHUB_FEED_TIMEOUT)
            } else {
                deadline.min(Instant::now() + REQUEST_TIMEOUT)
            };
            match Self::get_json_before::<VelopackAssetFeed>(url, self.get_asset_options(api), attempt_deadline) {
                Ok(mut feed) => {
                    // Both full packages and deltas are written under the local package directory.
                    feed.Assets.retain(|a| {
                        let (digest, len) = if a.SHA256.is_empty() { (&a.SHA1, 40) } else { (&a.SHA256, 64) };
                        a.PackageId.eq_ignore_ascii_case(&app.id) && !a.PackageId.is_empty()
                            && Version::parse(&a.Version).is_ok() && a.Size > 0
                            && a.FileName.ends_with(".nupkg") && !a.FileName.contains(['/', '\\', ':', '\0'])
                            && digest.len() == len && digest.bytes().all(|b| b.is_ascii_hexdigit())
                    });
                    if self.is_gitee() {
                        // A mirror feed is usable only with SHA256 and an attached package, checked below.
                        feed.Assets.retain(|a| a.SHA256.len() == 64 && a.SHA256.bytes().all(|b| b.is_ascii_hexdigit()));
                    }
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

    fn release_feed(&self, channel: &str, app: &Manifest, deadline: Instant) -> Result<VelopackAssetFeed, Error> {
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
        if self.is_gitee() {
            feed.Assets.retain(|a| releases.iter().any(|r| {
                r.find_asset(&a.FileName).is_some_and(|attachment| attachment.download_urls().next().is_some())
            }));
            if !feed.Assets.iter().any(|a| a.Type.eq_ignore_ascii_case("Full")) {
                return Err(Error::Other("Gitee feed has no attached full package.".to_string()));
            }
        }
        Ok(feed)
    }

    fn download_entry(&self, asset: &VelopackAsset, local_file: &Path, progress_sender: Option<Sender<i16>>, deadline: Instant, last_progress: &mut i16) -> Result<(), Error> {
        let releases = self.get_releases(deadline)?;
        let release_asset = releases.iter().find_map(|release| release.find_asset(&asset.FileName)).ok_or_else(|| {
            Error::Other(format!("Could not find asset '{}' in any GitHub release.", asset.FileName))
        })?;
        let mut error = Error::Other(format!("Could not find a valid URL for GitHub release asset '{}'.", asset.FileName));
        for (url, api) in release_asset.download_urls() {
            let result = download::download_url_to_file_with_size(url, local_file, Some(&self.get_asset_options(api)), Some(asset.Size), |p| {
                // Completion is reported only after verification; retries never move progress backwards.
                let p = p.min(99);
                if p > *last_progress {
                    *last_progress = p;
                    if let Some(sender) = &progress_sender { let _ = sender.send(p); }
                }
            }).and_then(|()| Self::verify_download(local_file, asset));
            match result {
                Ok(()) => {
                    if let Some(sender) = &progress_sender { let _ = sender.send(100); }
                    return Ok(());
                }
                Err(e) => error = e,
            }
        }
        // Never leave rejected bytes available for a later install or retry.
        let _ = std::fs::remove_file(local_file);
        Err(error)
    }

    // Keep the manager's size/hash rules here too: verification must fail before trying the next source.
    // The manager independently verifies again before promoting the package to an installable file.
    fn verify_download(file: &Path, asset: &VelopackAsset) -> Result<(), Error> {
        let size = file.metadata()?.len();
        if size != asset.Size {
            return Err(Error::SizeInvalid(file.to_path_buf(), asset.Size, size));
        }
        let (sha1, sha256) = misc::calculate_sha1_sha256(file)?;
        let (expected, actual) = if asset.SHA256.is_empty() { (&asset.SHA1, sha1) } else { (&asset.SHA256, sha256) };
        if !expected.eq_ignore_ascii_case(&actual) {
            return Err(Error::ChecksumInvalid(file.to_path_buf(), expected.clone(), actual));
        }
        Ok(())
    }
}

impl UpdateSource for GithubSource {
    fn get_release_feed(&self, channel: &str, app: &Manifest, _staged_user_id: &str) -> Result<VelopackAssetFeed, Error> {
        let deadline = Instant::now() + CHECK_TIMEOUT;
        let Some(mirror) = self.mirror_source() else {
            return self.release_feed(channel, app, deadline);
        };
        // Keep the combined check inside the app's 20-second deadline.
        let mirrored = mirror.release_feed(channel, app, Instant::now() + REQUEST_TIMEOUT);
        let github = self.release_feed(channel, app, deadline);
        let newest = |feed: &VelopackAssetFeed| feed.Assets.iter()
            .filter(|a| a.Type.eq_ignore_ascii_case("Full"))
            .filter_map(|a| Version::parse(&a.Version).ok()).max();
        match (mirrored, github) {
            // Equal versions keep GitHub metadata, including its complete delta chain and checksums.
            (Ok(mirror), Ok(github)) if newest(&mirror).is_some() && newest(&mirror) > newest(&github) => Ok(mirror),
            (_, Ok(github)) => Ok(github),
            (Ok(mirror), Err(_)) if newest(&mirror).is_some() => Ok(mirror),
            (_, Err(e)) => Err(e),
        }
    }

    fn download_release_entry(&self, asset: &VelopackAsset, local_file: &Path, progress_sender: Option<Sender<i16>>) -> Result<(), Error> {
        let mut last_progress = 0;
        if let Some(mirror) = self.mirror_source() {
            // Mirror bytes require SHA256 from the selected feed; SHA1-only packages keep the GitHub path.
            if asset.SHA256.len() == 64 && asset.SHA256.bytes().all(|b| b.is_ascii_hexdigit()) {
                match mirror.download_entry(asset, local_file, progress_sender.clone(), Instant::now() + REQUEST_TIMEOUT, &mut last_progress) {
                    Ok(()) => return Ok(()),
                    Err(e) => trace!("Gitee download failed; trying GitHub: {}", e),
                }
            }
        }
        self.download_entry(asset, local_file, progress_sender, Instant::now() + CHECK_TIMEOUT, &mut last_progress)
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

    const SHA256_A: &str = "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb";
    const MIRROR_LIST_PATH: &str = "/api/v5/repos/owner/repo/releases?per_page=15";

    fn package_feed(version: &str) -> String {
        format!(r#"{{"Assets":[{{"PackageId":"app","Version":"{version}","Type":"Full","FileName":"app-{version}-full.nupkg","Size":1,"SHA256":"{SHA256_A}"}}]}}"#)
    }

    // The same local server can stand in for either host; no public API or credentials are needed.
    fn mirror_responses(responses: Vec<(&'static str, &'static str, String)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let repo = format!("{}/owner/repo", origin);
        thread::spawn(move || {
            for (path, status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line.split_whitespace().nth(1), Some(path));
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" { break; }
                }
                let body = body.replace("{origin}", &origin);
                write!(stream, "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", status, body.len(), body).unwrap();
            }
        });
        repo
    }

    fn release(version: &str, attached: bool) -> String {
        let package = if attached {
            format!(r#",{{"name":"app-{version}-full.nupkg","browser_download_url":"{{origin}}/package"}}"#)
        } else { String::new() };
        format!(r#"[{{"tag_name":"v{version}","prerelease":false,"created_at":"2026-01-01T00:00:00Z","assets":[{{"name":"releases.win.json","browser_download_url":"{{origin}}/feed"}}{package}]}}]"#)
    }

    #[test]
    fn mirror_without_attached_package_falls_back_to_github() {
        let mirror = mirror_responses(vec![
            (MIRROR_LIST_PATH, "200 OK", release("2.0.0", false)),
            ("/feed", "200 OK", package_feed("2.0.0")),
        ]);
        let github = mirror_responses(vec![
            (LIST_PATH, "200 OK", release("1.0.0", true)),
            ("/feed", "200 OK", package_feed("1.0.0")),
        ]);
        let source = GithubSource::new(&github, None, false).with_gitee_mirror(&mirror);
        let feed = source.get_release_feed("win", &app(), "").unwrap();
        assert_eq!(feed.Assets[0].Version, "1.0.0");
    }

    #[test]
    fn missing_or_invalid_mirror_feed_still_checks_github() {
        for (status, body) in [("200 OK", "[]"), ("200 OK", "not JSON"), ("503 Service Unavailable", "")] {
            let mut responses = vec![(MIRROR_LIST_PATH, status, body.into())];
            if body != "[]" {
                responses.push(("/api/v5/repos/owner/repo/releases/latest", "503 Service Unavailable", String::new()));
            }
            let mirror = mirror_responses(responses);
            let github = mirror_responses(vec![
                (LIST_PATH, "200 OK", release("2.0.0", true)),
                ("/feed", "200 OK", package_feed("2.0.0")),
            ]);
            let source = GithubSource::new(&github, None, false).with_gitee_mirror(&mirror);
            assert_eq!(source.get_release_feed("win", &app(), "").unwrap().Assets[0].Version, "2.0.0");
        }
    }

    #[test]
    fn valid_mirror_download_does_not_need_github() {
        let mirror = mirror_responses(vec![
            (MIRROR_LIST_PATH, "200 OK", release("2.0.0", true)),
            ("/package", "200 OK", "a".into()),
        ]);
        // A closed local port makes accidental GitHub fallback fail without contacting the internet.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let github = format!("http://{}/owner/repo", listener.local_addr().unwrap());
        drop(listener);
        let source = GithubSource::new(&github, None, false).with_gitee_mirror(&mirror);
        let feed: VelopackAssetFeed = serde_json::from_str(&package_feed("2.0.0")).unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        source.download_release_entry(&feed.Assets[0], file.path(), None).unwrap();
        assert_eq!(std::fs::read(file.path()).unwrap(), b"a");
    }

    #[test]
    fn stale_mirror_cannot_hide_a_newer_github_package() {
        let mirror = mirror_responses(vec![
            (MIRROR_LIST_PATH, "200 OK", release("1.0.0", true)),
            ("/feed", "200 OK", package_feed("1.0.0")),
        ]);
        let github = mirror_responses(vec![
            (LIST_PATH, "200 OK", release("2.0.0", true)),
            ("/feed", "200 OK", package_feed("2.0.0")),
        ]);
        let source = GithubSource::new(&github, None, false).with_gitee_mirror(&mirror);
        assert_eq!(source.get_release_feed("win", &app(), "").unwrap().Assets[0].Version, "2.0.0");
    }

    #[test]
    fn equal_version_keeps_github_checksums_and_delta_plan() {
        let mirror = mirror_responses(vec![
            (MIRROR_LIST_PATH, "200 OK", release("2.0.0", true)),
            ("/feed", "200 OK", package_feed("2.0.0")),
        ]);
        let mut github_feed: VelopackAssetFeed = serde_json::from_str(&package_feed("2.0.0")).unwrap();
        github_feed.Assets[0].SHA256 = "f".repeat(64);
        let mut delta = github_feed.Assets[0].clone();
        delta.Type = "Delta".into();
        delta.FileName = "app-2.0.0-delta.nupkg".into();
        github_feed.Assets.push(delta);
        let github = mirror_responses(vec![
            (LIST_PATH, "200 OK", release("2.0.0", true)),
            ("/feed", "200 OK", serde_json::to_string(&github_feed).unwrap()),
        ]);
        let source = GithubSource::new(&github, None, false).with_gitee_mirror(&mirror);
        let feed = source.get_release_feed("win", &app(), "").unwrap();
        assert_eq!(feed.Assets.len(), 2);
        assert_eq!(feed.Assets[0].SHA256, "f".repeat(64));
        assert_eq!(feed.Assets[1].Type, "Delta");
    }

    #[test]
    fn sha1_only_package_skips_mirror_and_downloads_from_github() {
        let github = mirror_responses(vec![
            (LIST_PATH, "200 OK", release("2.0.0", true)),
            ("/package", "200 OK", "a".into()),
        ]);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mirror = format!("http://{}/owner/repo", listener.local_addr().unwrap());
        let source = GithubSource::new(&github, None, false).with_gitee_mirror(&mirror);
        let mut feed: VelopackAssetFeed = serde_json::from_str(&package_feed("2.0.0")).unwrap();
        feed.Assets[0].SHA256.clear();
        feed.Assets[0].SHA1 = "86f7e437faa5a7fce15d1ddcb9eaeaea377667b8".into();
        let file = tempfile::NamedTempFile::new().unwrap();
        source.download_release_entry(&feed.Assets[0], file.path(), None).unwrap();
        assert_eq!(std::fs::read(file.path()).unwrap(), b"a");
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    #[test]
    fn mirror_can_supply_a_valid_feed_when_github_is_unavailable() {
        let mirror = mirror_responses(vec![
            (MIRROR_LIST_PATH, "200 OK", release("2.0.0", true)),
            ("/feed", "200 OK", package_feed("2.0.0")),
        ]);
        let github = mirror_responses(vec![
            (LIST_PATH, "503 Service Unavailable", String::new()),
            ("/api/v3/repos/owner/repo/releases/latest", "503 Service Unavailable", String::new()),
        ]);
        let source = GithubSource::new(&github, None, false).with_gitee_mirror(&mirror);
        assert_eq!(source.get_release_feed("win", &app(), "").unwrap().Assets[0].Version, "2.0.0");
    }

    #[test]
    fn corrupt_mirror_bytes_fall_back_to_verified_github_bytes() {
        // Same length, wrong hash: a successful HTTP response is not a successful package download.
        let mirror = mirror_responses(vec![
            (MIRROR_LIST_PATH, "200 OK", release("2.0.0", true)),
            ("/package", "200 OK", "b".into()),
        ]);
        let github = mirror_responses(vec![
            (LIST_PATH, "200 OK", release("2.0.0", true)),
            ("/package", "200 OK", "a".into()),
        ]);
        let source = GithubSource::new(&github, None, false).with_gitee_mirror(&mirror);
        let feed: VelopackAssetFeed = serde_json::from_str(&package_feed("2.0.0")).unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        source.download_release_entry(&feed.Assets[0], file.path(), Some(tx)).unwrap();
        assert_eq!(std::fs::read(file.path()).unwrap(), b"a");
        let progress: Vec<_> = rx.try_iter().collect();
        assert_eq!(progress, (1..=100).collect::<Vec<i16>>());
    }

    #[test]
    fn rejected_packages_from_both_sources_are_not_kept() {
        let mirror = mirror_responses(vec![
            (MIRROR_LIST_PATH, "200 OK", release("2.0.0", true)),
            ("/package", "200 OK", "wrong size".into()),
        ]);
        let github = mirror_responses(vec![
            (LIST_PATH, "200 OK", release("2.0.0", true)),
            ("/package", "200 OK", "b".into()),
        ]);
        let source = GithubSource::new(&github, None, false).with_gitee_mirror(&mirror);
        let feed: VelopackAssetFeed = serde_json::from_str(&package_feed("2.0.0")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package.partial");
        assert!(source.download_release_entry(&feed.Assets[0], &path, None).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn gitee_created_at_and_beta_filter_are_supported() {
        let mirror = mirror_responses(vec![(MIRROR_LIST_PATH, "200 OK", r#"[
            {"tag_name":"v3.0.0-beta.1","prerelease":true,"created_at":"2026-01-03","assets":[]},
            {"tag_name":"v1.0.0","prerelease":false,"created_at":"2026-01-01","assets":[]},
            {"tag_name":"v2.0.0","prerelease":false,"created_at":"2026-01-02","assets":[]}
        ]"#.into())]);
        let source = GithubSource::new("https://github.com/owner/repo", None, false).with_gitee_mirror(&mirror);
        let releases = source.mirror_source().unwrap().get_releases(Instant::now() + CHECK_TIMEOUT).unwrap();
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0].created_at.as_deref(), Some("2026-01-02"));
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
