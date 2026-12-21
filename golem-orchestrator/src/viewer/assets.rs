//! The run viewer's files, embedded at build time (`build.rs`).

use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use std::io::Read;

/// One file of `src/viewer/web/`, embedded gzipped only: every browser
/// takes it so, and the rare client that doesn't gets it unzipped per
/// request, which is cheaper than a second copy in every binary.
pub struct Asset {
    /// Its path under `src/viewer/web/`, with `/` separators.
    pub path: &'static str,
    pub gzip: &'static [u8],
}

impl Asset {
    /// The file as written.
    pub fn raw(&self) -> Vec<u8> {
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(self.gzip)
            .read_to_end(&mut raw)
            .expect("an embedded asset is gzipped by build.rs");
        raw
    }
}

include!(concat!(env!("OUT_DIR"), "/viewer_assets.rs"));

/// The embedded file at `path`.
pub fn get(path: &str) -> Option<&'static Asset> {
    ASSETS.iter().find(|a| a.path == path)
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        _ => "text/plain; charset=utf-8",
    }
}

/// `asset`, gzipped when the request accepts it.
pub fn respond(asset: &Asset, request: &HeaderMap) -> Response {
    let gzip = request
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|e| e.trim().starts_with("gzip")));
    let mut response = if gzip {
        let mut r = asset.gzip.into_response();
        r.headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        r
    } else {
        asset.raw().into_response()
    };
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(asset.path)),
    );
    h.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_and_its_script_and_styles_are_embedded_and_gzipped() {
        for path in [
            "index.html",
            "app.js",
            "model.mjs",
            "app.css",
            "favicon.png",
        ] {
            let asset = get(path).unwrap_or_else(|| panic!("{path} embedded"));
            assert!(!asset.raw().is_empty(), "{path}");
            assert_eq!(&asset.gzip[..2], &[0x1f, 0x8b], "{path} gzipped");
        }
        assert!(get("../Cargo.toml").is_none());
    }

    #[test]
    fn each_file_the_page_loads_is_served_as_its_type() {
        for (path, kind) in [
            ("index.html", "text/html"),
            ("app.js", "text/javascript"),
            ("model.mjs", "text/javascript"),
            ("app.css", "text/css"),
            ("favicon.png", "image/png"),
        ] {
            assert!(content_type(path).starts_with(kind), "{path}");
        }
    }

    #[test]
    fn the_page_loads_nothing_from_beyond_the_daemon() {
        for asset in ASSETS {
            let loads = [".html", ".js", ".mjs", ".css"]
                .iter()
                .any(|ext| asset.path.ends_with(ext));
            if !loads {
                continue;
            }
            let raw = asset.raw();
            // SVG's namespace is a name the browser never fetches.
            let text = String::from_utf8_lossy(&raw).replace("http://www.w3.org/2000/svg", "");
            for scheme in ["http://", "https://", "//cdn", "url(//"] {
                assert!(
                    !text.contains(scheme),
                    "{} names {scheme}: the page must work offline",
                    asset.path
                );
            }
        }
    }

    #[test]
    fn a_request_that_does_not_take_gzip_gets_the_file_unzipped() {
        let asset = get("app.js").expect("app.js");
        let mut accepts = HeaderMap::new();
        accepts.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br, gzip;q=0.8"),
        );
        let zipped = respond(asset, &accepts);
        assert_eq!(zipped.headers()[header::CONTENT_ENCODING], "gzip");
        let plain = respond(asset, &HeaderMap::new());
        assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
        let source = concat!(env!("CARGO_MANIFEST_DIR"), "/src/viewer/web/app.js");
        assert_eq!(asset.raw(), std::fs::read(source).expect("read app.js"));
        assert_eq!(
            plain.headers()[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
    }
}
