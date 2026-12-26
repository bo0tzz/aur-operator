//! The AUR's metadata archive: every package, in the format of the RPC's
//! `info` answers, in one file. Resolution reads it instead of asking the RPC
//! about each name, which the AUR asks of bulk users of its RPC.
//!
//! The copy on disk is a cache. It is parsed for a planning round and dropped
//! after it, since the parsed archive takes about 100MB.

use std::collections::HashMap;
use std::io::BufReader;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use flate2::read::GzDecoder;
use tokio::io::AsyncWriteExt;

const FILE: &str = "packages-meta-ext-v1.json.gz";
const ETAG: &str = "packages-meta-ext-v1.etag";
const FETCH_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// What resolution needs of a package. The archive has 130,000 of them, so
/// the other fields aren't kept.
#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Entry {
    name: Box<str>,
    package_base: Box<str>,
    version: Box<str>,
    last_modified: i64,
    #[serde(default)]
    num_votes: u32,
    #[serde(default)]
    depends: Box<[Box<str>]>,
    #[serde(default)]
    make_depends: Box<[Box<str>]>,
    #[serde(default)]
    check_depends: Box<[Box<str>]>,
    #[serde(default)]
    provides: Box<[Box<str>]>,
    #[serde(default)]
    conflicts: Box<[Box<str>]>,
    #[serde(default)]
    replaces: Box<[Box<str>]>,
}

impl Entry {
    fn package(&self) -> raur::Package {
        let strings = |list: &[Box<str>]| list.iter().map(|s| s.to_string()).collect();
        raur::Package {
            name: self.name.to_string(),
            package_base: self.package_base.to_string(),
            version: self.version.to_string(),
            last_modified: self.last_modified,
            num_votes: self.num_votes,
            depends: strings(&self.depends),
            make_depends: strings(&self.make_depends),
            check_depends: strings(&self.check_depends),
            provides: strings(&self.provides),
            conflicts: strings(&self.conflicts),
            replaces: strings(&self.replaces),
            ..Default::default()
        }
    }
}

/// The name in a dependency string such as `foo>=1.2`.
pub fn dep_name(dep: &str) -> &str {
    dep.split(['<', '>', '=']).next().unwrap_or(dep)
}

pub struct Archive {
    /// Sorted by name.
    entries: Vec<Entry>,
    /// The name of a `provides` entry → the entries that have it.
    provided: HashMap<Box<str>, Vec<u32>>,
}

impl Archive {
    pub fn read(gzipped: impl std::io::Read) -> anyhow::Result<Archive> {
        let mut entries: Vec<Entry> = serde_json::from_reader(BufReader::new(GzDecoder::new(gzipped)))?;
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let mut provided: HashMap<Box<str>, Vec<u32>> = HashMap::new();
        for (i, entry) in entries.iter().enumerate() {
            for provide in &entry.provides {
                let name = dep_name(provide);
                match provided.get_mut(name) {
                    Some(providers) => providers.push(i as u32),
                    None => {
                        provided.insert(name.into(), vec![i as u32]);
                    }
                }
            }
        }
        Ok(Archive { entries, provided })
    }

    /// The copy in `dir`. None when there is none.
    pub fn open(dir: &Path) -> anyhow::Result<Option<Archive>> {
        let file = match std::fs::File::open(dir.join(FILE)) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).context("opening the archive"),
        };
        Archive::read(BufReader::new(file))
            .context("parsing the archive")
            .map(Some)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    fn entry(&self, name: &str) -> Option<&Entry> {
        let i = self.entries.binary_search_by(|e| (*e.name).cmp(name)).ok()?;
        Some(&self.entries[i])
    }

    pub fn info(&self, name: &str) -> Option<raur::Package> {
        self.entry(name).map(Entry::package)
    }

    /// What the RPC's search by `provides` finds for `name`, as aurweb does
    /// it: the packages with a `provides` entry of exactly that name, whatever
    /// its version, and the package of that name.
    pub fn providers(&self, name: &str) -> Vec<raur::Package> {
        let mut found: Vec<&Entry> = self
            .provided
            .get(name)
            .into_iter()
            .flatten()
            .map(|i| &self.entries[*i as usize])
            .collect();
        found.extend(self.entry(name));
        found.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        found.dedup_by(|a, b| a.name == b.name);
        found.into_iter().map(Entry::package).collect()
    }
}

pub enum Fetched {
    Downloaded(Archive),
    /// The copy in the directory is still what the AUR serves.
    NotModified,
}

/// Brings the copy in `dir` up to date with `url`. A failed download, or one
/// that isn't an archive, leaves the copy as it was.
pub async fn fetch(http: &reqwest::Client, url: &str, dir: &Path) -> anyhow::Result<Fetched> {
    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("creating {}", dir.display()))?;
    let file = dir.join(FILE);
    let etag_file = dir.join(ETAG);
    let known = match tokio::fs::try_exists(&file).await? {
        true => tokio::fs::read_to_string(&etag_file).await.ok(),
        false => None,
    };
    let mut request = http.get(url).timeout(FETCH_TIMEOUT);
    if let Some(etag) = &known {
        request = request.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let response = request.send().await?;
    if known.is_some() && response.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(Fetched::NotModified);
    }
    let mut response = response.error_for_status()?;
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let partial = dir.join(format!("{FILE}.part"));
    let mut out = tokio::fs::File::create(&partial).await?;
    while let Some(chunk) = response.chunk().await? {
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    drop(out);
    let archive = std::fs::File::open(&partial)
        .map_err(anyhow::Error::from)
        .and_then(Archive::read)
        .context("the download isn't a metadata archive");
    let archive = match archive {
        Ok(archive) => archive,
        Err(e) => {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(e);
        }
    };
    // No ETag on disk while it could describe another file than the one there.
    let _ = tokio::fs::remove_file(&etag_file).await;
    tokio::fs::rename(&partial, &file).await?;
    if let Some(etag) = etag {
        tokio::fs::write(&etag_file, etag).await?;
    }
    Ok(Fetched::Downloaded(archive))
}

/// Removes the copy in `dir`, so the next fetch downloads it again.
pub fn discard(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(ETAG));
    let _ = std::fs::remove_file(dir.join(FILE));
}

#[cfg(test)]
pub mod tests {
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use axum::response::IntoResponse;

    use super::*;

    pub fn gzip(pkgs: &[serde_json::Value]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(serde_json::to_string(pkgs).unwrap().as_bytes()).unwrap();
        gz.finish().unwrap()
    }

    /// A fake of the AUR's archive download, with its ETag.
    pub struct FakeArchive {
        pub body: std::sync::Mutex<Vec<u8>>,
        pub fails: AtomicBool,
        pub downloads: AtomicUsize,
        pub not_modified: AtomicUsize,
    }

    impl FakeArchive {
        pub fn new(pkgs: &[serde_json::Value]) -> Arc<Self> {
            Arc::new(FakeArchive {
                body: std::sync::Mutex::new(gzip(pkgs)),
                fails: AtomicBool::new(false),
                downloads: AtomicUsize::new(0),
                not_modified: AtomicUsize::new(0),
            })
        }

        pub fn set(&self, pkgs: &[serde_json::Value]) {
            *self.body.lock().unwrap() = gzip(pkgs);
        }

        pub fn set_body(&self, body: &[u8]) {
            *self.body.lock().unwrap() = body.to_vec();
        }

        pub fn downloads(&self) -> usize {
            self.downloads.load(Ordering::SeqCst)
        }

        pub fn not_modified(&self) -> usize {
            self.not_modified.load(Ordering::SeqCst)
        }

        pub fn router(self: &Arc<Self>) -> axum::Router {
            axum::Router::new()
                .route("/packages-meta-ext-v1.json.gz", axum::routing::get(download))
                .with_state(self.clone())
        }
    }

    async fn download(
        axum::extract::State(fake): axum::extract::State<Arc<FakeArchive>>,
        headers: axum::http::HeaderMap,
    ) -> axum::response::Response {
        if fake.fails.load(Ordering::SeqCst) {
            return axum::http::StatusCode::BAD_GATEWAY.into_response();
        }
        let body = fake.body.lock().unwrap().clone();
        let etag = format!("\"{:x}-{:x}\"", body.len(), body.iter().map(|b| *b as u64).sum::<u64>());
        if headers.get("if-none-match").and_then(|v| v.to_str().ok()) == Some(etag.as_str()) {
            fake.not_modified.fetch_add(1, Ordering::SeqCst);
            return (axum::http::StatusCode::NOT_MODIFIED, [("etag", etag)]).into_response();
        }
        fake.downloads.fetch_add(1, Ordering::SeqCst);
        ([("etag", etag)], body).into_response()
    }

    fn pkg(name: &str, provides: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "ID": 7, "Name": name, "PackageBaseID": 7, "PackageBase": format!("{name}-base"),
            "Version": "1.0-1", "Description": "…", "NumVotes": 3, "Popularity": 0.5, "OutOfDate": null,
            "Maintainer": "someone", "FirstSubmitted": 1_600_000_000, "LastModified": 1_700_000_000,
            "URLPath": format!("/cgit/aur.git/snapshot/{name}.tar.gz"),
            "Depends": ["glibc", "libbar>=2"], "MakeDepends": ["cmake"], "CheckDepends": ["check"],
            "Provides": provides, "Conflicts": ["old"], "Replaces": ["older"], "License": ["MIT"],
        })
    }

    fn names(pkgs: &[raur::Package]) -> Vec<&str> {
        pkgs.iter().map(|p| p.name.as_str()).collect()
    }

    #[test]
    fn answers_info_from_the_archive() {
        let bare = serde_json::json!({
            "ID": 8, "Name": "bare", "PackageBaseID": 8, "PackageBase": "bare", "Version": "2-1",
            "NumVotes": 0, "Popularity": 0.0, "FirstSubmitted": 0, "LastModified": 5,
        });
        let archive = Archive::read(gzip(&[pkg("zeta", &[]), bare, pkg("alpha", &["a"])]).as_slice()).unwrap();
        assert_eq!(archive.len(), 3);
        let zeta = archive.info("zeta").unwrap();
        assert_eq!(zeta.package_base, "zeta-base");
        assert_eq!(zeta.version, "1.0-1");
        assert_eq!(zeta.last_modified, 1_700_000_000);
        assert_eq!(zeta.depends, ["glibc", "libbar>=2"]);
        assert_eq!(zeta.make_depends, ["cmake"]);
        assert_eq!(zeta.check_depends, ["check"]);
        assert_eq!(zeta.conflicts, ["old"]);
        assert_eq!(zeta.replaces, ["older"]);
        assert!(archive.info("bare").unwrap().depends.is_empty());
        assert!(archive.info("zet").is_none());
        assert!(archive.info("zeta-base").is_none(), "a pkgbase isn't a package name");
    }

    #[test]
    fn searches_by_provides_the_way_aurweb_does() {
        let archive = Archive::read(
            gzip(&[
                pkg("libfoo", &[]),
                pkg("libfoo-git", &["libfoo=1.2", "libfoo.so=1-64"]),
                pkg("libfoo-bin", &["libfoo"]),
                pkg("foo-compat", &["libfoo>=1", "libfoo=0.9"]),
                pkg("libfoo-extras", &["libfoo-plugins"]),
            ])
            .as_slice(),
        )
        .unwrap();
        // A versioned entry matches by its name, and a package counts as providing itself.
        assert_eq!(
            names(&archive.providers("libfoo")),
            ["foo-compat", "libfoo", "libfoo-bin", "libfoo-git"]
        );
        assert_eq!(names(&archive.providers("libfoo.so")), ["libfoo-git"]);
        // A package with the name and no provider.
        assert_eq!(names(&archive.providers("libfoo-extras")), ["libfoo-extras"]);
        // The name is matched whole, and a version in the query matches nothing.
        assert!(archive.providers("libfo").is_empty());
        assert!(archive.providers("foo").is_empty());
        assert!(archive.providers("libfoo=1.2").is_empty());
    }

    #[tokio::test]
    async fn a_refresh_downloads_only_what_changed() {
        let fake = FakeArchive::new(&[pkg("one", &[])]);
        let url = format!(
            "{}/packages-meta-ext-v1.json.gz",
            crate::controller::rpc::tests::serve(fake.router()).await
        );
        let http = reqwest::Client::new();
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().join("archive");
        assert!(Archive::open(&dir).unwrap().is_none());

        let downloaded = |fetched| match fetched {
            Fetched::Downloaded(archive) => Some(archive.len()),
            Fetched::NotModified => None,
        };
        assert_eq!(downloaded(fetch(&http, &url, &dir).await.unwrap()), Some(1));
        assert_eq!(Archive::open(&dir).unwrap().unwrap().len(), 1);

        assert_eq!(downloaded(fetch(&http, &url, &dir).await.unwrap()), None);
        assert_eq!((fake.downloads(), fake.not_modified()), (1, 1));
        assert_eq!(Archive::open(&dir).unwrap().unwrap().len(), 1);

        fake.set(&[pkg("one", &[]), pkg("two", &[])]);
        assert_eq!(downloaded(fetch(&http, &url, &dir).await.unwrap()), Some(2));
        assert_eq!(Archive::open(&dir).unwrap().unwrap().len(), 2);

        // A download that isn't an archive keeps the copy and its ETag.
        fake.set_body(b"<html>try again later</html>");
        assert!(fetch(&http, &url, &dir).await.is_err());
        assert_eq!(Archive::open(&dir).unwrap().unwrap().len(), 2);
        fake.set(&[pkg("one", &[]), pkg("two", &[])]);
        assert_eq!(downloaded(fetch(&http, &url, &dir).await.unwrap()), None);

        // A failed download keeps the copy.
        fake.fails.store(true, Ordering::SeqCst);
        assert!(fetch(&http, &url, &dir).await.is_err());
        assert_eq!(Archive::open(&dir).unwrap().unwrap().len(), 2);

        // Without the file its ETag isn't sent, so the archive comes whole.
        fake.fails.store(false, Ordering::SeqCst);
        std::fs::remove_file(dir.join(FILE)).unwrap();
        assert_eq!(downloaded(fetch(&http, &url, &dir).await.unwrap()), Some(2));
        assert_eq!(fake.downloads(), 4);
    }
}
