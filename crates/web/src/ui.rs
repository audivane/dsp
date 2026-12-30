//! The built web UI: `index.html` with the gateway marker, its build hash
//! and content policy, and the other built files.

use anyhow::{Context, Result};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};

/// The gateway marker, carrying the page's build: `hello.build`.
pub fn marker(build: &str) -> String {
    format!("<meta name=\"avdsp-gateway\" content=\"{build}\">")
}

pub struct Ui {
    dir: Option<PathBuf>,
    pub index: String,
    pub build: String,
    pub csp: String,
}

/// Packaged UI files: `/usr/share/audivane-dsp/web` on Unix, `web` next to
/// the program elsewhere.
pub fn default_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        Some(PathBuf::from("/usr/share/audivane-dsp/web"))
    }
    #[cfg(not(unix))]
    {
        std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|d| d.join("web")))
    }
}

/// Insert `tag` right after `<head ...>` (or at the start).
fn inject(html: &str, tag: &str) -> String {
    let lower = html.to_ascii_lowercase();
    if let Some(start) = lower.find("<head")
        && let Some(end) = lower[start..].find('>')
    {
        let at = start + end + 1;
        return format!("{}\n    {tag}{}", &html[..at], &html[at..]);
    }
    format!("{tag}\n{html}")
}

/// SHA-256 hashes of the inline scripts, for the content policy.
fn inline_script_hashes(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = lower[from..].find("<script") {
        let open = from + i;
        let Some(gt) = lower[open..].find('>') else {
            break;
        };
        let body_start = open + gt + 1;
        let Some(close) = lower[body_start..].find("</script") else {
            break;
        };
        let body_end = body_start + close;
        let tag = &lower[open..body_start];
        if !tag.contains(" src=") && !tag.contains(" src =") {
            let h = Sha256::digest(&html.as_bytes()[body_start..body_end]);
            out.push(format!("'sha256-{}'", STANDARD.encode(h)));
        }
        from = body_end;
    }
    out
}

fn policy(hashes: &[String]) -> String {
    let mut script = String::from("script-src 'self'");
    for h in hashes {
        script.push(' ');
        script.push_str(h);
    }
    format!(
        "default-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; \
         object-src 'none'; {script}; style-src 'self' 'unsafe-inline'; img-src 'self' data:; \
         font-src 'self'; form-action 'self'"
    )
}

impl Ui {
    /// The build is a hash of the built page; the served page carries it
    /// in its marker, so a page knows the build it was loaded from.
    pub fn from_index(html: &str, dir: Option<PathBuf>) -> Self {
        let digest = Sha256::digest(html.as_bytes());
        let build: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
        let index = inject(html, &marker(&build));
        let csp = policy(&inline_script_hashes(&index));
        Self {
            dir,
            index,
            build,
            csp,
        }
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("index.html");
        let html = std::fs::read_to_string(&path).with_context(|| {
            format!(
                "cannot read the web UI at {} (build it with `npm run build` in app/ and pass --ui app/dist)",
                path.display()
            )
        })?;
        Ok(Self::from_index(&html, Some(dir.to_path_buf())))
    }

    pub fn index_response(&self) -> Response {
        (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            self.index.clone(),
        )
            .into_response()
    }

    /// The page by another name goes to `/`, which carries the marker.
    pub fn to_root() -> Response {
        (
            StatusCode::SEE_OTHER,
            [(header::LOCATION, "/"), (header::CACHE_CONTROL, "no-store")],
        )
            .into_response()
    }

    /// A built file, or 404. Only plain names below the UI folder, no
    /// hidden files and no directory listings. `index.html`, by any name
    /// that reaches it, redirects to `/`.
    pub async fn file(&self, uri_path: &str) -> Response {
        let not_found = || StatusCode::NOT_FOUND.into_response();
        let Some(dir) = &self.dir else {
            return not_found();
        };
        let rel = uri_path.trim_start_matches('/');
        if rel.is_empty() || rel.contains(['\\', '\0', '%']) {
            return not_found();
        }
        let rel_path = Path::new(rel);
        let clean = rel_path.components().all(|c| match c {
            Component::Normal(n) => !n.to_string_lossy().starts_with('.'),
            _ => false,
        });
        if !clean {
            return not_found();
        }
        let path = dir.join(rel_path);
        let (Ok(real), Ok(root)) = (
            tokio::fs::canonicalize(&path).await,
            tokio::fs::canonicalize(dir).await,
        ) else {
            return not_found();
        };
        if !real.starts_with(&root) {
            return not_found();
        }
        let is_index = real.parent() == Some(root.as_path())
            && real
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("index.html"));
        if is_index {
            return Self::to_root();
        }
        match tokio::fs::metadata(&real).await {
            Ok(m) if m.is_file() => {}
            _ => return not_found(),
        }
        let Ok(bytes) = tokio::fs::read(&real).await else {
            return not_found();
        };
        let cache = if rel.starts_with("assets/") {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        let mut resp = bytes.into_response();
        let h = resp.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(content_type(rel)),
        );
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
        resp
    }
}

fn content_type(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("html") => "text/html; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "<!doctype html>\n<html><head>\n<script>var a = 1;</script>\n\
        <script type=\"module\" src=\"/assets/index-abc.js\"></script></head><body></body></html>";

    #[test]
    fn the_marker_goes_into_head_and_inline_scripts_are_hashed() {
        let ui = Ui::from_index(PAGE, None);
        let head = ui.index.find("<head>").unwrap();
        let tag = format!("<meta name=\"avdsp-gateway\" content=\"{}\">", ui.build);
        let at = ui.index.find(&tag).unwrap();
        assert!(at > head && at < ui.index.find("<script").unwrap());
        let h = STANDARD.encode(Sha256::digest(b"var a = 1;"));
        assert!(ui.csp.contains(&format!("'sha256-{h}'")));
        assert_eq!(ui.csp.matches("'sha256-").count(), 1);
        assert!(ui.csp.contains("frame-ancestors 'none'"));
        assert_eq!(ui.build.len(), 16);
        assert_ne!(Ui::from_index("<head></head>", None).build, ui.build);
    }

    #[tokio::test]
    async fn files_stay_inside_the_ui_folder() {
        let dir = tempfile::tempdir().unwrap();
        let ui_dir = dir.path().join("web");
        std::fs::create_dir_all(ui_dir.join("assets")).unwrap();
        std::fs::write(ui_dir.join("index.html"), PAGE).unwrap();
        std::fs::write(ui_dir.join("assets/index-abc.js"), "x").unwrap();
        std::fs::write(ui_dir.join(".env"), "x").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "x").unwrap();
        let ui = Ui::load(&ui_dir).unwrap();
        let ok = ui.file("/assets/index-abc.js").await;
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(
            ok.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        // The page itself, by any name, goes to `/`.
        for alias in ["/index.html", "//index.html"] {
            let r = ui.file(alias).await;
            assert_eq!(r.status(), StatusCode::SEE_OTHER, "{alias}");
            assert_eq!(r.headers()[header::LOCATION], "/");
        }
        for bad in [
            "/../secret.txt",
            "/assets/../../secret.txt",
            "/assets",
            "/.env",
            "/%2e%2e/secret.txt",
            "/missing.js",
        ] {
            assert_eq!(ui.file(bad).await.status(), StatusCode::NOT_FOUND, "{bad}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("secret.txt"), ui_dir.join("link.txt"))
                .unwrap();
            assert_eq!(ui.file("/link.txt").await.status(), StatusCode::NOT_FOUND);
        }
    }

    #[tokio::test]
    async fn favicons_are_served_with_their_types_and_no_cache() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), PAGE).unwrap();
        std::fs::write(dir.path().join("favicon.svg"), "<svg></svg>").unwrap();
        std::fs::write(dir.path().join("favicon.ico"), b"ico").unwrap();
        std::fs::write(dir.path().join("apple-touch-icon.png"), b"png").unwrap();
        let ui = Ui::load(dir.path()).unwrap();
        for (path, content_type) in [
            ("/favicon.svg", "image/svg+xml"),
            ("/favicon.ico", "image/x-icon"),
            ("/apple-touch-icon.png", "image/png"),
        ] {
            let resp = ui.file(path).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            assert_eq!(resp.headers()[header::CONTENT_TYPE], content_type, "{path}");
            assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-cache", "{path}");
        }
    }
}
