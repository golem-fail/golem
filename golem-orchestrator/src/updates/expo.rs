//! The Expo half of the update server: read an `expo export` folder and answer
//! the Expo Updates protocol (version 1) from it.
//!
//! The install script writes, for each platform, `expo export`'s output plus
//! two files of its own: [`RUNTIME_VERSION_FILE`], the runtime version the
//! export was made for, and [`EXPO_CONFIG_FILE`], the public Expo config that
//! the manifest carries as `extra.expoClient`.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use base64::Engine;
use md5::Digest;
use ring::digest::{digest, SHA256};

/// The runtime version the export was made for, as text.
pub const RUNTIME_VERSION_FILE: &str = "runtimeVersion";
/// `expo config --type public --json`, written beside the export.
pub const EXPO_CONFIG_FILE: &str = "expoConfig.json";
const METADATA_FILE: &str = "metadata.json";
/// The files an export is read from besides those its metadata lists, which
/// a new export always rewrites.
pub const STAMPED_FILES: [&str; 3] = [METADATA_FILE, RUNTIME_VERSION_FILE, EXPO_CONFIG_FILE];
const BOUNDARY: &str = "golem-expo-updates";

/// One platform's export, read and hashed.
#[derive(Debug, Clone)]
pub struct Export {
    dir: PathBuf,
    pub runtime_version: String,
    /// The update id: the export's contents and its time. An app that stored
    /// the same contents from an earlier run, under that run's older time,
    /// would refuse them as older than its build.
    pub id: String,
    /// The later of when golem began serving and when the export was written
    /// (after any build in this run): later than the build the app runs, and
    /// than any update it stored before, which expo-updates requires of an
    /// update it loads.
    created_at: String,
    /// The bundle's path, relative to the export folder.
    pub launch_asset: String,
    files: Vec<ExportFile>,
    expo_client: serde_json::Value,
}

/// A file the manifest lists, and so the only files the server serves.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExportFile {
    path: String,
    content_type: &'static str,
    file_extension: String,
    hash: String,
    key: String,
}

impl Export {
    /// Read the export for `platform` in `dir`, served since `since`.
    pub fn load(dir: &Path, platform: &str, since: chrono::DateTime<chrono::Utc>) -> Result<Self> {
        let metadata_path = dir.join(METADATA_FILE);
        let metadata_bytes = std::fs::read(&metadata_path)
            .with_context(|| format!("reading {}", metadata_path.display()))?;
        let metadata: serde_json::Value = serde_json::from_slice(&metadata_bytes)
            .with_context(|| format!("parsing {}", metadata_path.display()))?;
        let runtime_version = read_text(&dir.join(RUNTIME_VERSION_FILE))?;
        let config_path = dir.join(EXPO_CONFIG_FILE);
        let config_bytes = std::fs::read(&config_path)
            .with_context(|| format!("reading {}", config_path.display()))?;
        let expo_client: serde_json::Value = serde_json::from_slice(&config_bytes)
            .with_context(|| format!("parsing {}", config_path.display()))?;

        let platform_files = &metadata["fileMetadata"][platform];
        let Some(bundle) = platform_files["bundle"].as_str() else {
            bail!(
                "{} has no {platform} bundle: the export was made for another platform",
                metadata_path.display()
            );
        };
        let mut files = vec![ExportFile::read(dir, bundle, None)?];
        for asset in platform_files["assets"].as_array().into_iter().flatten() {
            let (Some(path), Some(ext)) = (asset["path"].as_str(), asset["ext"].as_str()) else {
                bail!(
                    "{} lists an asset without path and ext",
                    metadata_path.display()
                );
            };
            files.push(ExportFile::read(dir, path, Some(ext))?);
        }

        let written = std::fs::metadata(&metadata_path)
            .and_then(|m| m.modified())
            .map(chrono::DateTime::<chrono::Utc>::from)
            .with_context(|| format!("reading the time of {}", metadata_path.display()))?;
        let created_at = since
            .max(written)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut identity = metadata_bytes.clone();
        for part in [
            config_bytes.as_slice(),
            runtime_version.as_bytes(),
            created_at.as_bytes(),
        ] {
            identity.push(0);
            identity.extend_from_slice(part);
        }

        Ok(Self {
            dir: dir.to_path_buf(),
            runtime_version,
            id: uuid_of(&hex(digest(&SHA256, &identity).as_ref())),
            created_at,
            launch_asset: bundle.to_string(),
            files,
            expo_client,
        })
    }

    /// The manifest, with asset URLs under `base_url` (`http://localhost:8090`).
    pub fn manifest(&self, base_url: &str, platform: &str) -> serde_json::Value {
        let asset = |f: &ExportFile| {
            serde_json::json!({
                "hash": f.hash,
                "key": f.key,
                "fileExtension": f.file_extension,
                "contentType": f.content_type,
                "url": format!("{base_url}/assets/{platform}/{}", f.path),
            })
        };
        serde_json::json!({
            "id": self.id,
            "createdAt": self.created_at,
            "runtimeVersion": self.runtime_version,
            "launchAsset": asset(&self.files[0]),
            "assets": self.files[1..].iter().map(asset).collect::<Vec<_>>(),
            "metadata": {},
            "extra": { "expoClient": self.expo_client },
        })
    }

    /// The file at `path` and its content type, if the manifest lists it.
    pub fn file(&self, path: &str) -> Option<(PathBuf, &'static str)> {
        self.files
            .iter()
            .find(|f| f.path == path)
            .map(|f| (self.dir.join(&f.path), f.content_type))
    }

    /// Why a launch would not run this update, if it would not. expo-updates
    /// waits for an update on launch only up to `fallbackToCacheTimeout`;
    /// past it, the app launches its own JS and downloads the update for the
    /// next launch.
    pub fn launch_problem(&self) -> Option<String> {
        let timeout = &self.expo_client["updates"]["fallbackToCacheTimeout"];
        match timeout.as_u64() {
            Some(ms) if ms > 0 => None,
            _ => {
                Some(format!(
                "the app config's updates.fallbackToCacheTimeout is {}, so the app launches its \
                 own JS before the update downloads. Set it to 30000 in the config the build uses",
                if timeout.is_null() { "not set".to_string() } else { timeout.to_string() }
            ))
            }
        }
    }
}

impl ExportFile {
    /// `ext` is `None` for the bundle.
    fn read(dir: &Path, path: &str, ext: Option<&str>) -> Result<Self> {
        let bytes = std::fs::read(dir.join(path))
            .with_context(|| format!("reading {}", dir.join(path).display()))?;
        let sha = digest(&SHA256, &bytes);
        Ok(Self {
            path: path.to_string(),
            content_type: ext.map_or("application/javascript", content_type),
            file_extension: format!(".{}", ext.unwrap_or("bundle")),
            hash: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha.as_ref()),
            // The bundle's asset registry names each asset by its MD5, and
            // expo-updates on iOS finds a downloaded asset by this key.
            key: hex(&md5::Md5::digest(&bytes)),
        })
    }
}

/// A protocol-1 response body: one multipart part named `name` holding
/// `json`. Returns the content type and the body.
pub fn multipart(name: &str, json: &serde_json::Value) -> (String, Vec<u8>) {
    let body = format!(
        "--{BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\"{name}\"\r\n\
         Content-Type: application/json; charset=utf-8\r\n\r\n\
         {json}\r\n\
         --{BOUNDARY}--\r\n"
    );
    (
        format!("multipart/mixed; boundary={BOUNDARY}"),
        body.into_bytes(),
    )
}

/// The directive that tells the app it already runs the served update.
pub fn no_update_available() -> serde_json::Value {
    serde_json::json!({ "type": "noUpdateAvailable" })
}

fn read_text(path: &Path) -> Result<String> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let text = text.trim();
    if text.is_empty() {
        bail!("{} is empty", path.display());
    }
    Ok(text.to_string())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The first 32 hex digits of `hex`, written as a UUID.
fn uuid_of(hex: &str) -> String {
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn content_type(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "json" => "application/json",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "html" => "text/html",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A small export for `platform`: a bundle, one PNG, the metadata and the
    /// two files the install script adds.
    pub(crate) fn write_export(dir: &Path, platform: &str, bundle: &[u8], runtime: &str) {
        let bundle_path = format!("_expo/static/js/{platform}/index-abc.hbc");
        std::fs::create_dir_all(dir.join(format!("_expo/static/js/{platform}"))).expect("mkdir");
        std::fs::create_dir_all(dir.join("assets")).expect("mkdir");
        std::fs::write(dir.join(&bundle_path), bundle).expect("bundle");
        std::fs::write(dir.join("assets/0b218d03"), b"\x89PNG fake").expect("asset");
        let metadata = serde_json::json!({
            "version": 0,
            "bundler": "metro",
            "fileMetadata": { platform: {
                "bundle": bundle_path,
                "assets": [{ "path": "assets/0b218d03", "ext": "png" }],
            }},
        });
        std::fs::write(dir.join(METADATA_FILE), metadata.to_string()).expect("metadata");
        std::fs::write(dir.join(RUNTIME_VERSION_FILE), format!("{runtime}\n")).expect("rv");
        std::fs::write(
            dir.join(EXPO_CONFIG_FILE),
            r#"{"name":"app","slug":"app","extra":{"apiUrl":"https://api.example.com"},"updates":{"fallbackToCacheTimeout":30000}}"#,
        )
        .expect("config");
    }

    #[test]
    fn the_manifest_lists_the_bundle_and_assets_with_their_hashes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(tmp.path(), "ios", b"bundle-1", "rv1");
        let export = Export::load(tmp.path(), "ios", t0()).expect("load");
        let m = export.manifest("http://localhost:8090", "ios");

        assert_eq!(m["runtimeVersion"], "rv1");
        assert_eq!(m["id"], export.id.as_str());
        let launch = &m["launchAsset"];
        assert_eq!(launch["contentType"], "application/javascript");
        assert_eq!(launch["fileExtension"], ".bundle");
        assert_eq!(
            launch["url"],
            "http://localhost:8090/assets/ios/_expo/static/js/ios/index-abc.hbc"
        );
        // SHA-256 of "bundle-1", base64url without padding, as Expo expects.
        let sha = digest(&SHA256, b"bundle-1");
        assert_eq!(
            launch["hash"],
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha.as_ref())
        );
        // The key is the file's MD5, as the bundle names its assets.
        assert_eq!(launch["key"], "87ebcec0b3430e06af463c9080e05289");
        let asset = &m["assets"][0];
        assert_eq!(asset["contentType"], "image/png");
        assert_eq!(asset["fileExtension"], ".png");
        assert_eq!(m["assets"].as_array().map(Vec::len), Some(1));
        assert_eq!(m["metadata"], serde_json::json!({}));
    }

    #[test]
    fn a_launch_runs_the_update_only_if_the_app_waits_for_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(tmp.path(), "ios", b"b", "rv1");
        let load = || Export::load(tmp.path(), "ios", t0()).expect("load");
        assert_eq!(load().launch_problem(), None);
        for (config, shown) in [
            (r#"{"updates":{"fallbackToCacheTimeout":0}}"#, "is 0"),
            (r#"{"updates":{}}"#, "is not set"),
            (r#"{"name":"app"}"#, "is not set"),
        ] {
            std::fs::write(tmp.path().join(EXPO_CONFIG_FILE), config).expect("w");
            let problem = load().launch_problem().expect(config);
            assert!(problem.contains(shown), "{config}: {problem}");
        }
    }

    #[test]
    fn the_public_config_is_the_manifests_expo_client() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(tmp.path(), "android", b"b", "rv1");
        let m = Export::load(tmp.path(), "android", t0())
            .expect("load")
            .manifest("http://localhost:8090", "android");
        assert_eq!(
            m["extra"]["expoClient"]["extra"]["apiUrl"],
            "https://api.example.com"
        );
    }

    /// A serving start later than any export a test writes.
    pub(crate) fn t0() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2100-01-02T03:04:05.678Z")
            .expect("time")
            .into()
    }

    #[test]
    fn the_id_is_a_uuid_that_changes_only_with_the_export() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(tmp.path(), "ios", b"bundle-1", "rv1");
        let first = Export::load(tmp.path(), "ios", t0()).expect("load").id;
        assert_eq!(first.len(), 36);
        assert_eq!(first.matches('-').count(), 4);

        // Rewriting the same export keeps the id.
        write_export(tmp.path(), "ios", b"bundle-1", "rv1");
        assert_eq!(
            Export::load(tmp.path(), "ios", t0()).expect("load").id,
            first
        );

        // The metadata names the bundle by hash, so new JS means new metadata.
        let metadata = std::fs::read_to_string(tmp.path().join(METADATA_FILE)).expect("read");
        std::fs::write(
            tmp.path().join(METADATA_FILE),
            metadata.replace("abc", "abd"),
        )
        .expect("write");
        std::fs::copy(
            tmp.path().join("_expo/static/js/ios/index-abc.hbc"),
            tmp.path().join("_expo/static/js/ios/index-abd.hbc"),
        )
        .expect("copy");
        let new_js = Export::load(tmp.path(), "ios", t0()).expect("load").id;
        assert_ne!(new_js, first);

        // And with each new serving of the same export.
        write_export(tmp.path(), "ios", b"bundle-1", "rv1");
        let later = t0() + chrono::Duration::seconds(1);
        assert_ne!(
            Export::load(tmp.path(), "ios", later).expect("load").id,
            first
        );

        // So does a change to the public config alone, or to the runtime.
        write_export(tmp.path(), "ios", b"bundle-1", "rv1");
        std::fs::write(tmp.path().join(EXPO_CONFIG_FILE), r#"{"name":"other"}"#).expect("w");
        assert_ne!(
            Export::load(tmp.path(), "ios", t0()).expect("load").id,
            first
        );
        write_export(tmp.path(), "ios", b"bundle-1", "rv2");
        assert_ne!(
            Export::load(tmp.path(), "ios", t0()).expect("load").id,
            first
        );
    }

    fn created_at(dir: &Path, since: chrono::DateTime<chrono::Utc>) -> String {
        Export::load(dir, "ios", since)
            .expect("load")
            .manifest("http://localhost:1", "ios")["createdAt"]
            .as_str()
            .expect("str")
            .to_string()
    }

    #[test]
    fn created_at_is_when_golem_began_serving_if_the_export_is_older() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(tmp.path(), "ios", b"b", "rv1");
        let later = chrono::Utc::now() + chrono::Duration::hours(1);
        assert_eq!(
            created_at(tmp.path(), later),
            later.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        );
    }

    #[test]
    fn created_at_is_when_the_export_was_written_if_after_serving_began() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let before = chrono::Utc::now() - chrono::Duration::seconds(5);
        write_export(tmp.path(), "ios", b"b", "rv1");
        let created = created_at(tmp.path(), chrono::DateTime::UNIX_EPOCH);
        assert!(created.as_str() > before.to_rfc3339().as_str(), "{created}");
    }

    #[test]
    fn only_files_the_manifest_lists_are_served() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(tmp.path(), "ios", b"b", "rv1");
        let export = Export::load(tmp.path(), "ios", t0()).expect("load");
        let (path, ty) = export.file("assets/0b218d03").expect("listed");
        assert_eq!(path, tmp.path().join("assets/0b218d03"));
        assert_eq!(ty, "image/png");
        assert!(export.file("metadata.json").is_none());
        assert!(export.file("../../etc/passwd").is_none());
    }

    #[test]
    fn an_export_for_the_other_platform_or_without_its_files_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_export(tmp.path(), "ios", b"b", "rv1");
        let err = Export::load(tmp.path(), "android", t0()).expect_err("no android bundle");
        assert!(format!("{err:#}").contains("no android bundle"), "{err:#}");

        std::fs::remove_file(tmp.path().join(RUNTIME_VERSION_FILE)).expect("rm");
        assert!(Export::load(tmp.path(), "ios", t0()).is_err());
    }

    #[test]
    fn a_response_is_one_multipart_part_named_as_asked() {
        let (ty, body) = multipart("directive", &no_update_available());
        assert_eq!(ty, "multipart/mixed; boundary=golem-expo-updates");
        let body = String::from_utf8(body).expect("utf8");
        assert!(body.starts_with("--golem-expo-updates\r\n"), "{body}");
        assert!(body.contains("name=\"directive\""), "{body}");
        assert!(body.contains(r#"{"type":"noUpdateAvailable"}"#), "{body}");
        assert!(body.ends_with("--golem-expo-updates--\r\n"), "{body}");
    }
}
