//! The browser fleet viewer package, served under `/ui/`.
//!
//! `scripts/build-browser-ui.sh` writes a package directory whose
//! `manifest.json` names every file with its SHA-256. The server loads the
//! package once at startup: each listed file is read, size-checked and
//! digest-checked, and kept in memory. Requests are answered only from that
//! set, so no request path ever reaches the filesystem. The stable HTML shell
//! binds its asset URLs to the manifest digest. Even when the server upgrades
//! between requests, an old module cannot receive a new build's WASM or font.

use cap_fs_ext::{DirExt as _, FollowSymlinks, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, OpenOptions};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use crate::web_framework::{Response, ResponseBody, StatusCode};

/// The only package schema this server reads.
pub const UI_PACKAGE_SCHEMA: &str = "ft-browser-ui-package-v2";
const BUILD_TOKEN: &str = "__FT_UI_BUILD_SHA256__";
const MANIFEST_FILE: &str = "manifest.json";
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FILES: usize = 256;
const MAX_PATH_BYTES: usize = 200;
const MAX_SHELL_BYTES: usize = 256 * 1024;

/// Content security policy for the viewer page: same-origin everything,
/// WebAssembly compilation allowed, no inline script, no framing.
pub const UI_CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; \
style-src 'self'; font-src 'self'; connect-src 'self'; img-src 'self' data:; \
base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Why a package was refused. Startup fails with this rather than serving a
/// partial or unverified viewer.
#[derive(Debug, thiserror::Error)]
pub enum UiAssetError {
    #[error("browser UI package manifest: {0}")]
    Manifest(String),
    #[error("browser UI package path {path:?} is not allowed: {reason}")]
    Path { path: String, reason: &'static str },
    #[error("browser UI package file {path:?}: {reason}")]
    File { path: String, reason: String },
    #[error("browser UI package file {path:?} does not match its manifest digest")]
    Digest { path: String },
    #[error("browser UI package is too large: {0}")]
    Limit(String),
}

/// One served file.
#[derive(Debug)]
pub struct UiAsset {
    content_type: &'static str,
    bytes: Arc<Vec<u8>>,
    etag: String,
}

impl UiAsset {
    #[must_use]
    pub fn content_type(&self) -> &'static str {
        self.content_type
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// A verified package, keyed by its manifest-relative path.
#[derive(Debug)]
pub struct UiAssetSet {
    files: BTreeMap<String, UiAsset>,
    manifest_sha256: String,
}

#[derive(serde::Deserialize)]
struct Manifest {
    schema: String,
    files: BTreeMap<String, String>,
}

fn path_error(path: &str, reason: &'static str) -> UiAssetError {
    UiAssetError::Path {
        path: path.to_string(),
        reason,
    }
}

/// A manifest path is relative, ASCII, and made of plain components.
fn validate_relative_path(path: &str) -> Result<(), UiAssetError> {
    if path.is_empty() || path.len() > MAX_PATH_BYTES {
        return Err(path_error(path, "empty or too long"));
    }
    if !path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'/'))
    {
        return Err(path_error(
            path,
            "only ASCII letters, digits, '.', '-', '_' and '/'",
        ));
    }
    for component in path.split('/') {
        if component.is_empty() {
            return Err(path_error(path, "empty component or leading/trailing '/'"));
        }
        if component.starts_with('.') {
            return Err(path_error(path, "dot components and hidden files"));
        }
    }
    if path == MANIFEST_FILE {
        return Err(path_error(path, "the manifest lists files, not itself"));
    }
    Ok(())
}

fn content_type_for(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("woff2") => "font/woff2",
        Some("json") => "application/json",
        _ => "text/plain; charset=utf-8",
    }
}

/// Read below an opened package root without following directory or file
/// symlinks. Each component is opened relative to its pinned parent, so a
/// concurrent rename cannot redirect a later component outside the package.
fn read_bounded(root: &Dir, display: &str, limit: u64) -> Result<Vec<u8>, UiAssetError> {
    let file_error = |reason: String| UiAssetError::File {
        path: display.to_string(),
        reason,
    };
    let mut parts = display.split('/').peekable();
    let mut directory = root.try_clone().map_err(|e| file_error(e.to_string()))?;
    let mut leaf = display;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            leaf = part;
            break;
        }
        directory = directory
            .open_dir_nofollow(part)
            .map_err(|e| file_error(e.to_string()))?;
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt as _;
        // Opening an attacker-replaced FIFO must not block startup before we
        // can validate the type of the opened descriptor.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = directory
        .open_with(leaf, &options)
        .map_err(|e| file_error(e.to_string()))?;
    let meta = file.metadata().map_err(|e| file_error(e.to_string()))?;
    if !meta.file_type().is_file() {
        return Err(file_error("not a regular file".to_string()));
    }
    if meta.len() > limit {
        return Err(file_error(format!("{} bytes exceeds {limit}", meta.len())));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| file_error(e.to_string()))?;
    if bytes.len() as u64 > limit {
        return Err(file_error(format!("grew past {limit} bytes while reading")));
    }
    Ok(bytes)
}

impl UiAssetSet {
    /// Load and verify the package rooted at `dir`.
    pub fn load(dir: &Path) -> Result<Self, UiAssetError> {
        // The operator chooses the ambient root. All package-controlled names
        // are resolved under this single opened capability, never ambiently.
        let root = Dir::open_ambient_dir(dir, cap_std::ambient_authority()).map_err(|e| {
            UiAssetError::File {
                path: dir.display().to_string(),
                reason: e.to_string(),
            }
        })?;
        let manifest_bytes = read_bounded(&root, MANIFEST_FILE, MAX_MANIFEST_BYTES)?;
        let manifest_sha256 = hex::encode(Sha256::digest(&manifest_bytes));
        let manifest: Manifest = serde_json::from_slice(&manifest_bytes)
            .map_err(|e| UiAssetError::Manifest(e.to_string()))?;
        if manifest.schema != UI_PACKAGE_SCHEMA {
            return Err(UiAssetError::Manifest(format!(
                "schema {:?}, expected {UI_PACKAGE_SCHEMA:?}",
                manifest.schema
            )));
        }
        if !manifest.files.contains_key("index.html") {
            return Err(UiAssetError::Manifest("no index.html".to_string()));
        }
        if manifest.files.len() > MAX_FILES {
            return Err(UiAssetError::Limit(format!(
                "{} files exceeds {MAX_FILES}",
                manifest.files.len()
            )));
        }

        let mut files = BTreeMap::new();
        let mut total: u64 = 0;
        for (rel, expected) in &manifest.files {
            validate_relative_path(rel)?;
            let expected = expected.to_ascii_lowercase();
            if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(UiAssetError::Manifest(format!(
                    "{rel:?}: digest is not SHA-256 hex"
                )));
            }
            let mut bytes = read_bounded(&root, rel, MAX_FILE_BYTES)?;
            let original_len = bytes.len() as u64;
            total += original_len;
            if total > MAX_TOTAL_BYTES {
                return Err(UiAssetError::Limit(format!(
                    "over {MAX_TOTAL_BYTES} bytes in total"
                )));
            }
            if hex::encode(Sha256::digest(&bytes)) != expected {
                return Err(UiAssetError::Digest { path: rel.clone() });
            }
            if rel == "index.html" {
                if bytes.len() > MAX_SHELL_BYTES {
                    return Err(UiAssetError::Limit("HTML shell is too large".to_string()));
                }
                let template = std::str::from_utf8(&bytes)
                    .map_err(|_| UiAssetError::Manifest("HTML shell is not UTF-8".to_string()))?;
                let tokens = template.matches(BUILD_TOKEN).count();
                if tokens == 0 || tokens > MAX_FILES {
                    return Err(UiAssetError::Manifest(
                        "HTML shell must contain bounded build-pinned asset references".to_string(),
                    ));
                }
                bytes = template.replace(BUILD_TOKEN, &manifest_sha256).into_bytes();
                total = total - original_len + bytes.len() as u64;
                if total > MAX_TOTAL_BYTES {
                    return Err(UiAssetError::Limit(format!(
                        "rendered shell exceeds the {MAX_TOTAL_BYTES} byte package budget"
                    )));
                }
            }
            let etag = if rel == "index.html" {
                format!("\"{}\"", hex::encode(Sha256::digest(&bytes)))
            } else {
                format!("\"{expected}\"")
            };
            files.insert(
                rel.clone(),
                UiAsset {
                    content_type: content_type_for(rel),
                    bytes: Arc::new(bytes),
                    etag,
                },
            );
        }
        Ok(Self {
            files,
            manifest_sha256,
        })
    }

    /// Manifest-relative paths of every served file.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// Exact public URL for one verified file. HTML remains an uncached entry
    /// point; every other asset is bound to this one package generation.
    #[must_use]
    pub fn route(&self, path: &str) -> String {
        if path == "index.html" {
            "/ui/index.html".to_string()
        } else {
            format!("/ui/{}/{path}", self.manifest_sha256)
        }
    }

    #[must_use]
    pub fn get(&self, path: &str) -> Option<&UiAsset> {
        self.files.get(path)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// SHA-256 of the manifest: the identity of this package build.
    #[must_use]
    pub fn manifest_sha256(&self) -> &str {
        &self.manifest_sha256
    }

    /// The response for one manifest path. Unknown paths are 404.
    #[must_use]
    pub fn response(&self, path: &str) -> Response {
        let Some(asset) = self.files.get(path) else {
            return Response::with_status(StatusCode::NOT_FOUND)
                .header("content-type", b"text/plain; charset=utf-8".to_vec())
                .header("x-content-type-options", b"nosniff".to_vec())
                .body(ResponseBody::Bytes(b"not found".to_vec()));
        };
        let mut response = Response::with_status(StatusCode::OK)
            .header("content-type", asset.content_type.as_bytes().to_vec())
            .header("x-content-type-options", b"nosniff".to_vec())
            .header("etag", asset.etag.as_bytes().to_vec())
            .header("referrer-policy", b"no-referrer".to_vec());
        if asset.content_type.starts_with("text/html") {
            response = response
                .header("cache-control", b"no-store".to_vec())
                .header(
                    "content-security-policy",
                    UI_CONTENT_SECURITY_POLICY.as_bytes().to_vec(),
                )
                .header("x-frame-options", b"DENY".to_vec());
        } else {
            // No pane content or session bootstrap is stored in this set.
            // The exact digest route cannot ever serve another build's bytes.
            response = response.header(
                "cache-control",
                b"public, max-age=31536000, immutable".to_vec(),
            );
        }
        response.body(ResponseBody::Bytes(asset.bytes.as_ref().clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_framework::FrameworkResponseBody;

    fn write_package(dir: &Path, files: &[(&str, &[u8])], tamper: Option<&str>) {
        let mut listed = BTreeMap::new();
        for (rel, bytes) in files {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            let digest = if Some(*rel) == tamper {
                "0".repeat(64)
            } else {
                hex::encode(Sha256::digest(bytes))
            };
            listed.insert((*rel).to_string(), digest);
        }
        let manifest = serde_json::json!({ "schema": UI_PACKAGE_SCHEMA, "files": listed });
        std::fs::write(
            dir.join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }

    fn body(response: &Response) -> Vec<u8> {
        match response.body_ref() {
            FrameworkResponseBody::Bytes(bytes) => bytes.clone(),
            _ => panic!("expected a bytes body"),
        }
    }

    fn header<'a>(response: &'a Response, name: &str) -> Option<&'a [u8]> {
        response
            .headers()
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_slice())
    }

    const FILES: &[(&str, &[u8])] = &[
        (
            "index.html",
            b"<!doctype html><title>viewer</title><script type=\"module\" src=\"./__FT_UI_BUILD_SHA256__/app.mjs\"></script>",
        ),
        ("app.mjs", b"export {};"),
        ("pkg/viewer_bg.wasm", b"\0asm\x01\0\0\0"),
    ];

    #[test]
    fn verified_package_serves_listed_files_with_types_and_headers() {
        let dir = tempfile::tempdir().unwrap();
        write_package(dir.path(), FILES, None);
        let set = UiAssetSet::load(dir.path()).expect("package loads");
        assert_eq!(set.len(), 3);
        assert_eq!(set.manifest_sha256().len(), 64);

        let index = set.response("index.html");
        assert_eq!(index.status(), StatusCode::OK);
        let index_body = String::from_utf8(body(&index)).unwrap();
        assert_eq!(
            index_body,
            std::str::from_utf8(FILES[0].1)
                .unwrap()
                .replace(BUILD_TOKEN, set.manifest_sha256())
        );
        assert!(!index_body.contains(BUILD_TOKEN));
        assert_eq!(header(&index, "cache-control"), Some(&b"no-store"[..]));
        assert_eq!(
            header(&index, "content-type"),
            Some(&b"text/html; charset=utf-8"[..])
        );
        assert!(header(&index, "content-security-policy").is_some());
        assert_eq!(header(&index, "x-frame-options"), Some(&b"DENY"[..]));

        let wasm = set.response("pkg/viewer_bg.wasm");
        assert_eq!(
            header(&wasm, "content-type"),
            Some(&b"application/wasm"[..])
        );
        assert_eq!(
            header(&wasm, "x-content-type-options"),
            Some(&b"nosniff"[..])
        );
        assert!(header(&wasm, "content-security-policy").is_none());
        assert_eq!(
            header(&wasm, "cache-control"),
            Some(&b"public, max-age=31536000, immutable"[..])
        );
        assert_eq!(
            header(&wasm, "etag"),
            Some(format!("\"{}\"", hex::encode(Sha256::digest(FILES[2].1))).as_bytes())
        );
        assert_eq!(
            set.route("pkg/viewer_bg.wasm"),
            format!("/ui/{}/pkg/viewer_bg.wasm", set.manifest_sha256())
        );
        assert_eq!(set.route("index.html"), "/ui/index.html");
    }

    #[test]
    fn unlisted_and_traversal_paths_are_not_found() {
        let dir = tempfile::tempdir().unwrap();
        write_package(dir.path(), FILES, None);
        std::fs::write(dir.path().join("secret.txt"), b"on disk but unlisted").unwrap();
        let set = UiAssetSet::load(dir.path()).unwrap();
        for path in [
            "secret.txt",
            "../index.html",
            "manifest.json",
            "pkg/../index.html",
            "",
        ] {
            assert_eq!(
                set.response(path).status(),
                StatusCode::NOT_FOUND,
                "{path:?}"
            );
        }
    }

    #[test]
    fn tampered_file_refuses_the_whole_package() {
        let dir = tempfile::tempdir().unwrap();
        write_package(dir.path(), FILES, Some("app.mjs"));
        let err = UiAssetSet::load(dir.path()).unwrap_err();
        assert!(
            matches!(err, UiAssetError::Digest { ref path } if path == "app.mjs"),
            "{err}"
        );
    }

    #[test]
    fn replacement_package_has_a_distinct_namespace_and_keeps_opened_bytes() {
        let dir = tempfile::tempdir().unwrap();
        write_package(dir.path(), FILES, None);
        let first = UiAssetSet::load(dir.path()).unwrap();
        let old_route = first.route("app.mjs");
        let replacement = [
            FILES[0],
            ("app.mjs", b"export const generation = 2;".as_slice()),
            ("pkg/viewer_bg.wasm", b"second-wasm-build".as_slice()),
        ];
        write_package(dir.path(), &replacement, None);
        let second = UiAssetSet::load(dir.path()).unwrap();
        assert_ne!(first.manifest_sha256(), second.manifest_sha256());
        assert_ne!(old_route, second.route("app.mjs"));
        assert_eq!(body(&first.response("app.mjs")), FILES[1].1);
        assert_eq!(body(&second.response("app.mjs")), replacement[1].1);
        for (set, other) in [(&first, &second), (&second, &first)] {
            let html = String::from_utf8(body(&set.response("index.html"))).unwrap();
            assert!(html.contains(set.manifest_sha256()));
            assert!(!html.contains(other.manifest_sha256()));
        }
    }

    #[test]
    fn unpinned_invalid_or_unbounded_html_shell_is_refused() {
        for bytes in [
            b"<script src=\"./app.mjs\"></script>".as_slice(),
            b"\xff__FT_UI_BUILD_SHA256__".as_slice(),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write_package(dir.path(), &[("index.html", bytes)], None);
            assert!(matches!(
                UiAssetSet::load(dir.path()),
                Err(UiAssetError::Manifest(_))
            ));
        }
        let dir = tempfile::tempdir().unwrap();
        let many_tokens = BUILD_TOKEN.repeat(MAX_FILES + 1);
        write_package(dir.path(), &[("index.html", many_tokens.as_bytes())], None);
        assert!(matches!(
            UiAssetSet::load(dir.path()),
            Err(UiAssetError::Manifest(_))
        ));
        let oversized = format!("{BUILD_TOKEN}{}", " ".repeat(MAX_SHELL_BYTES));
        write_package(dir.path(), &[("index.html", oversized.as_bytes())], None);
        assert!(matches!(
            UiAssetSet::load(dir.path()),
            Err(UiAssetError::Limit(_))
        ));
    }

    #[test]
    fn manifest_paths_must_be_plain_relative_names() {
        for bad in [
            "../etc/passwd",
            "/abs.js",
            "pkg//x.js",
            ".hidden",
            "pkg/.x",
            "a\\b.js",
            "manifest.json",
            "sp ace.js",
        ] {
            assert!(validate_relative_path(bad).is_err(), "{bad:?} accepted");
        }
        for good in [
            "index.html",
            "pkg/FrankenTerm_bg.wasm",
            "fonts/pragmasevka-nf-subset.woff2",
        ] {
            validate_relative_path(good).unwrap_or_else(|e| panic!("{good:?}: {e}"));
        }
    }

    #[test]
    fn wrong_schema_missing_index_and_missing_file_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILE),
            br#"{"schema":"other","files":{"index.html":"00"}}"#,
        )
        .unwrap();
        assert!(matches!(
            UiAssetSet::load(dir.path()),
            Err(UiAssetError::Manifest(_))
        ));

        let dir = tempfile::tempdir().unwrap();
        write_package(dir.path(), &FILES[1..], None);
        assert!(matches!(
            UiAssetSet::load(dir.path()),
            Err(UiAssetError::Manifest(_))
        ));

        let dir = tempfile::tempdir().unwrap();
        write_package(dir.path(), FILES, None);
        std::fs::remove_file(dir.path().join("app.mjs")).unwrap();
        assert!(matches!(
            UiAssetSet::load(dir.path()),
            Err(UiAssetError::File { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        write_package(dir.path(), FILES, None);
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("x.mjs"), b"export {};").unwrap();
        std::fs::remove_file(dir.path().join("app.mjs")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("x.mjs"), dir.path().join("app.mjs"))
            .unwrap();
        assert!(matches!(
            UiAssetSet::load(dir.path()),
            Err(UiAssetError::File { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn intermediate_directory_symlinks_cannot_escape_the_package() {
        let dir = tempfile::tempdir().unwrap();
        write_package(dir.path(), FILES, None);
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("viewer_bg.wasm"), FILES[2].1).unwrap();
        std::fs::rename(dir.path().join("pkg"), dir.path().join("original-pkg")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("pkg")).unwrap();
        assert!(matches!(
            UiAssetSet::load(dir.path()),
            Err(UiAssetError::File { path, .. }) if path == "pkg/viewer_bg.wasm"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn manifest_symlinks_and_nonregular_assets_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        write_package(dir.path(), FILES, None);
        std::fs::rename(
            dir.path().join(MANIFEST_FILE),
            dir.path().join("original-manifest.json"),
        )
        .unwrap();
        std::os::unix::fs::symlink("original-manifest.json", dir.path().join(MANIFEST_FILE))
            .unwrap();
        assert!(matches!(
            UiAssetSet::load(dir.path()),
            Err(UiAssetError::File { .. })
        ));

        let dir = tempfile::tempdir().unwrap();
        write_package(dir.path(), FILES, None);
        std::fs::rename(dir.path().join("app.mjs"), dir.path().join("original.mjs")).unwrap();
        std::fs::create_dir(dir.path().join("app.mjs")).unwrap();
        assert!(matches!(
            UiAssetSet::load(dir.path()),
            Err(UiAssetError::File { .. })
        ));
    }
}
