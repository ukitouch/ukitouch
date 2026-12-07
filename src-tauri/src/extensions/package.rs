use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager, State};
use zip::ZipArchive;

use crate::extensions::host::ExtensionHost;

const PLATFORMS: [&str; 3] = ["linux", "android", "windows"];

/// The extension's kind (native/frontend).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    /// `entry` is a JS file loaded into the webview.
    Frontend,
    /// `entry` is an executable run as a sidecar.
    Native,
}

/// An extension this one needs.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Requirement {
    pub publisher: String,
    pub name: String,
    /// Platforms that need this requirement, empty means every platform.
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionManifest {
    pub publisher: String,
    pub name: String,
    pub version: String,
    pub kind: Kind,
    /// The extension's entry file.
    pub entry: String,
    #[serde(default)]
    pub style: Option<String>,
    /// Extensions this one depends on.
    #[serde(default)]
    pub requires: Vec<Requirement>,
    /// Minimum ukitouch version, `x.x.x`.
    #[serde(default)]
    pub min_app_version: Option<String>,
    #[serde(default)]
    pub platforms: Vec<String>,
}

impl ExtensionManifest {
    /// Read `manifest.json` from an extension directory.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join("manifest.json");
        let text = fs::read_to_string(&path).map_err(|e| format!("read manifest: {e}"))?;
        serde_json::from_str(&text).map_err(|e| format!("parse manifest: {e}"))
    }

    /// `publisher.name`: the extension id and its directory name.
    pub fn id(&self) -> String {
        return format!("{}.{}", self.publisher, self.name);
    }

    pub fn is_native(&self) -> bool {
        self.kind == Kind::Native
    }

    /// Validate the manifest.
    pub fn validate(&self) -> Result<(), String> {
        if !valid_name(&self.publisher) {
            return Err(format!(
                "publisher: {:?} must be ascii alphanumeric, '_' or '-'",
                self.publisher
            ));
        }
        if !valid_name(&self.name) {
            return Err(format!(
                "name: {:?} must be ascii alphanumeric, '_' or '-'",
                self.name
            ));
        }
        if !valid_file(&self.entry) {
            return Err(format!("entry: {:?} must be a plain file name", self.entry));
        }
        if let Some(min) = self
            .min_app_version
            .as_deref()
            .filter(|v| parse_version(v).is_none())
        {
            return Err(format!("minAppVersion: {:?} must be x.x.x", min));
        }
        for platform in &self.platforms {
            if !PLATFORMS.contains(&platform.as_str()) {
                return Err(format!(
                    "platforms: {:?} is not one of {}",
                    platform,
                    PLATFORMS.join(", ")
                ));
            }
        }
        for dep in &self.requires {
            if !valid_name(&dep.publisher) || !valid_name(&dep.name) {
                return Err(format!(
                    "requires: {}.{} must be ascii alphanumeric, '_' or '-'",
                    dep.publisher, dep.name
                ));
            }
            for platform in &dep.platforms {
                if !PLATFORMS.contains(&platform.as_str()) {
                    return Err(format!(
                        "requires: {}.{} platform {platform:?} is not one of {}",
                        dep.publisher,
                        dep.name,
                        PLATFORMS.join(", ")
                    ));
                }
            }
            if let Some(url) = dep.url.as_deref().filter(|u| !u.is_empty()) {
                if !url.starts_with("https://") {
                    return Err(format!("requires: url {url:?} must start with https://"));
                }
            }
        }
        Ok(())
    }

    /// Whether this package is declared to run on this platform.
    ///
    /// An empty list means every platform.
    pub fn support(&self) -> bool {
        self.platforms.is_empty() || self.platforms.iter().any(|p| p == std::env::consts::OS)
    }

    /// `None` when the host version satisfies `minAppVersion`, otherwise `Some(minAppVersion)`.
    pub fn incompatibility(&self, host_version: &str) -> Option<&str> {
        self.min_app_version
            .as_deref()
            .filter(|min| version_gt(min, host_version))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionMeta {
    pub id: String,
    pub name: String,
    pub version: String,
    pub dir: String,
    pub requires: Vec<Requirement>,
    /// `Some(minAppVersion)` when the current app version does not meet it.
    pub needs_version: Option<String>,
}

/// Result of an install attempt: written, blocked
#[derive(Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum InstallOutcome {
    Installed {
        meta: ExtensionMeta,
    },
    OverrideConfirm {
        id: String,
        existing_version: String,
        incoming_version: String,
    },
}

/// List extensions installed under `<appDataDir>/extensions/`.
#[tauri::command]
pub fn list_installed_extensions(app: AppHandle) -> Result<Vec<ExtensionMeta>, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app data dir: {e}"))?
        .join("extensions");
    let host_version = app.package_info().version.to_string();
    scan_extensions(&dir, &host_version).map_err(|e| format!("scan {}: {e}", dir.display()))
}

/// Read an extension's manifest.json from a directory.
#[tauri::command]
pub fn read_extension_manifest(dir: String) -> Result<ExtensionManifest, String> {
    ExtensionManifest::load(Path::new(&dir))
}

/// Read any file from an extension directory.
#[tauri::command]
pub fn read_extension_file(dir: String, file: String) -> Result<String, String> {
    let path = resolve_extension_file(&Path::new(&dir), &file)?;
    fs::read_to_string(&path).map_err(|e| format!("read file {}: {e}", path.display()))
}

/// Resolve `file` inside `dir`, rejecting anything that escapes it.
fn resolve_extension_file(dir: &Path, file: &str) -> Result<PathBuf, String> {
    let base = dir.canonicalize().map_err(|e| e.to_string())?;
    let path = base
        .join(file)
        .canonicalize()
        .map_err(|e| format!("{file}: {e}"))?;
    if !path.starts_with(&base) {
        return Err(format!("invalid path for {file}"));
    }
    Ok(path)
}

/// Scan extensions in given `dir`.
fn scan_extensions(dir: &Path, app_version: &str) -> Result<Vec<ExtensionMeta>, std::io::Error> {
    let mut out = Vec::new();
    if !dir.is_dir() {
        return Ok(out);
    }

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path: PathBuf = entry.path();
        let hidden = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.starts_with('.'))
            .unwrap_or(true);
        if hidden || !path.is_dir() {
            continue;
        }

        let Ok(mf) = ExtensionManifest::load(&path) else {
            continue;
        };
        if mf.validate().is_err() || !mf.support() || !path.join(&mf.entry).is_file() {
            continue;
        }

        let needs_version = mf.incompatibility(app_version).map(str::to_string);
        out.push(ExtensionMeta {
            id: mf.id(),
            name: mf.name,
            version: mf.version,
            dir: path.to_string_lossy().into_owned(),
            requires: mf.requires,
            needs_version,
        });
    }
    Ok(out)
}

/// Install an extension from a zip into `<appDataDir>/extensions/<id>/`.
#[tauri::command]
pub async fn install_extension(
    app: AppHandle,
    host: State<'_, ExtensionHost>,
    zip_base64: String,
    force: bool,
) -> Result<InstallOutcome, String> {
    let _guard = host.install_lock.lock().await;
    let exts_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app data dir: {e}"))?
        .join("extensions");
    let bytes = STANDARD
        .decode(&zip_base64)
        .map_err(|e| format!("bad package data: {e}"))?;
    let mut zip = ZipArchive::new(Cursor::new(bytes)).map_err(|_| "not a zip file")?;

    // validity check
    let manifest_text = {
        let mut f = zip
            .by_name("manifest.json")
            .map_err(|_| "missing manifest.json".to_string())?;
        let mut s = String::new();
        f.read_to_string(&mut s)
            .map_err(|e| format!("read manifest: {e}"))?;
        s
    };
    let mf: ExtensionManifest =
        serde_json::from_str(&manifest_text).map_err(|e| format!("bad manifest: {e}"))?;
    mf.validate()
        .map_err(|e| format!("invalid manifest for {}: {e}", mf.id()))?;
    let id = mf.id();
    if !mf.support() {
        return Err(format!("{id} does not support {}", std::env::consts::OS));
    }

    // check current app version if satisfied
    let host_version = app.package_info().version.to_string();
    if let Some(min) = mf.incompatibility(&host_version) {
        return Err(format!(
            "{id} needs ukitouch version higher than {min}, but currently it is {host_version}"
        ));
    }

    zip.by_name(&mf.entry)
        .map_err(|_| format!("{id}: missing entry file: {}", mf.entry))?;

    // lower version handle
    let dest = exts_dir.join(&id);
    let existing_version = fs::read_to_string(dest.join("manifest.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<ExtensionManifest>(&t).ok())
        .map(|m| m.version);
    if !force
        && !existing_version
            .as_deref()
            .is_none_or(|v| version_gt(&mf.version, v))
    {
        return Ok(InstallOutcome::OverrideConfirm {
            id,
            existing_version: existing_version.unwrap_or_default(),
            incoming_version: mf.version,
        });
    }

    // install new
    // TODO: is there any memory-only way?
    let tmp = exts_dir.join(format!(".tmp-{id}"));
    if tmp.exists() {
        fs::remove_dir_all(&tmp).map_err(|e| format!("clean tmp: {e}"))?;
    }
    fs::create_dir_all(&tmp).map_err(|e| format!("create tmp: {e}"))?;

    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| format!("read entry: {e}"))?;
        let Some(rel) = entry.enclosed_name() else {
            return Err(format!("unsafe path in zip: {}", entry.name()));
        };
        let out = tmp.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out).map_err(|e| format!("mkdir: {e}"))?;
        } else {
            if let Some(p) = out.parent() {
                fs::create_dir_all(p).map_err(|e| format!("mkdir: {e}"))?;
            }
            let mut f = fs::File::create(&out).map_err(|e| format!("create: {e}"))?;
            std::io::copy(&mut entry, &mut f).map_err(|e| format!("extract: {e}"))?;

            // unix os needs to set permissions
            #[cfg(unix)]
            if let Some(mode) = entry.unix_mode() {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&out, fs::Permissions::from_mode(mode));
            }
        }
    }

    // stop it before replacing the dir
    if mf.is_native() {
        host.shutdown(&id).await;
    }

    if dest.exists() {
        fs::remove_dir_all(&dest).map_err(|e| format!("clean dest: {e}"))?;
    }
    fs::rename(&tmp, &dest).map_err(|e| format!("install: {e}"))?;

    // Bring the native entry up without waiting for a restart.
    if mf.is_native() {
        if let Err(e) = host.launch(app, id.clone(), dest.join(&mf.entry)).await {
            eprintln!("[extensions] launch {id}: {e}");
        }
    }

    Ok(InstallOutcome::Installed {
        meta: ExtensionMeta {
            id,
            name: mf.name,
            version: mf.version,
            dir: dest.to_string_lossy().into_owned(),
            requires: mf.requires,
            needs_version: None,
        },
    })
}

/// Remove an installed extension from `<appDataDir>/extensions/<id>/`.
#[tauri::command]
pub async fn uninstall_extension(
    app: AppHandle,
    host: State<'_, ExtensionHost>,
    id: String,
) -> Result<(), String> {
    if !valid_id(&id) {
        return Err("invalid extension id".into());
    }

    let _guard = host.install_lock.lock().await;
    host.shutdown(&id).await;

    let exts_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app data dir: {e}"))?
        .join("extensions");
    for dir in [exts_dir.join(&id), exts_dir.join(format!(".tmp-{id}"))] {
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|e| format!("remove {id}: {e}"))?;
        }
    }
    Ok(())
}

/// Ascii alphanumeric, `_`, `-` are allowed.
fn valid_name(part: &str) -> bool {
    !part.is_empty()
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// A plain file name inside the extension directory.
fn valid_file(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// `publisher.name`.
fn valid_id(id: &str) -> bool {
    match id.split_once('.') {
        Some((publisher, name)) => valid_name(publisher) && valid_name(name),
        None => false,
    }
}

/// Versions are `x.x.x`. Returns `None` if that shape is not met.
fn parse_version(v: &str) -> Option<[u32; 3]> {
    let mut parts = v.trim().split('.');
    let out = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ];
    parts.next().is_none().then_some(out)
}

/// Whether `a`'s version is greater than `b`.
fn version_gt(a: &str, b: &str) -> bool {
    match (parse_version(a), parse_version(b)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> ExtensionManifest {
        ExtensionManifest {
            publisher: "test".into(),
            name: "ext".into(),
            version: "1.0.0".into(),
            kind: Kind::Frontend,
            entry: "index.js".into(),
            style: None,
            requires: vec![],
            min_app_version: None,
            platforms: vec![],
        }
    }

    fn req(overrides: impl Fn(&mut Requirement)) -> Requirement {
        let mut r = Requirement {
            publisher: "ok".into(),
            name: "dep".into(),
            platforms: vec![],
            url: None,
        };
        overrides(&mut r);
        r
    }

    #[test]
    fn parse_version_shape() {
        // `x.x.x` parses, surrounding whitespace is tolerated
        assert_eq!(parse_version("1.2.3"), Some([1, 2, 3]));
        assert_eq!(parse_version(" 1.2.3 "), Some([1, 2, 3]));
        assert_eq!(parse_version(""), None, "empty");
        assert_eq!(parse_version("1.2"), None, "too few parts");
        assert_eq!(parse_version("1.2.3.4"), None, "too many parts");
        assert_eq!(parse_version("a.b.c"), None, "non-numeric parts");
        assert_eq!(
            parse_version("1.x.3"),
            None,
            "non-numeric part in the middle"
        );
        assert_eq!(parse_version("1.2."), None, "trailing dot");
        assert_eq!(parse_version("-1.2.3"), None, "negative number");
    }

    #[test]
    fn version_gt_numeric_not_lexical() {
        assert!(version_gt("1.0.1", "1.0.0"));
        assert!(!version_gt("1.0.9", "1.0.10"));
        assert!(version_gt("2.0.0", "1.9.9"));
        assert!(!version_gt("1.0.0", "1.0.0"));

        // unparseable sides are never "greater"
        assert!(!version_gt("abc", "1.0.0"));
        assert!(!version_gt("1.0.0", "1.0"));
    }

    #[test]
    fn valid_id_shape() {
        assert!(valid_id("test.ext"));
        assert!(!valid_id("test"));
        assert!(!valid_id("a.b.c"));
        assert!(!valid_id(""));
    }

    #[test]
    fn validate_names() {
        let mut m = manifest();
        m.validate().unwrap();

        m.publisher = "a b".into();
        assert!(m.validate().is_err());

        m = manifest();
        m.name = "a.b".into();
        assert!(m.validate().is_err());
    }

    #[test]
    fn validate_entry() {
        // (entry, expected ok): must be a plain file name, no paths
        for (entry, ok) in [
            ("index.js", true),      // plain file name
            (".", false),            // path element
            ("..", false),           // path element
            ("../bad.js", false),    // traversal attempt
            ("sub/index.js", false), // nested path
            ("", false),             // empty
            ("a b.js", false),       // disallowed character
        ] {
            let mut m = manifest();
            m.entry = entry.into();
            assert_eq!(m.validate().is_ok(), ok, "{entry}");
        }
    }

    #[test]
    fn validate_min_app_version() {
        let mut m = manifest();
        m.min_app_version = Some("1.2".into());
        assert!(m.validate().is_err());

        m.min_app_version = Some("1.2.3".into());
        m.validate().unwrap();
    }

    #[test]
    fn validate_platforms() {
        let mut m = manifest();
        m.platforms = vec!["myos".into()];
        assert!(m.validate().is_err());

        m.platforms = vec![std::env::consts::OS.into()];
        m.validate().unwrap();
    }

    #[test]
    fn validate_requires() {
        let mut m = manifest();
        m.requires = vec![req(|_| ())];
        m.validate().unwrap();

        m.requires = vec![req(|r| r.publisher = "bad name".into())];
        assert!(m.validate().is_err());

        m.requires = vec![req(|r| r.name = "".into())];
        assert!(m.validate().is_err());

        m.requires = vec![req(|r| r.platforms = vec!["myos".into()])];
        assert!(m.validate().is_err());

        m.requires = vec![req(|r| r.url = Some("ftp://x".into()))];
        assert!(m.validate().is_err());

        m.requires = vec![req(|r| r.url = Some("http://x".into()))];
        assert!(m.validate().is_err());

        // empty url is allowed
        m.requires = vec![req(|r| r.url = Some("".into()))];
        m.validate().unwrap();

        m.requires = vec![req(|r| r.url = Some("https://x".into()))];
        m.validate().unwrap();
    }

    #[test]
    fn incompatibility() {
        let mut m = manifest();
        assert_eq!(m.incompatibility("1.0.0"), None);

        m.min_app_version = Some("1.0.0".into());
        assert_eq!(m.incompatibility("1.0.0"), None);

        m.min_app_version = Some("1.0.1".into());
        assert_eq!(m.incompatibility("1.0.0"), Some("1.0.1"));
    }

    #[test]
    fn resolve_file_stays_in_dir() {
        let tmp = std::env::temp_dir().join(format!("ukitouch-test-{}", std::process::id()));
        let dir = tmp.join("pub.ext");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("index.js"), "ok").unwrap();
        fs::write(tmp.join("outside.txt"), "secret").unwrap();

        for (file, ok) in [
            ("index.js", true),
            ("./index.js", true),
            ("../outside.txt", false),
            ("../../etc/passwd", false),
        ] {
            let r = resolve_extension_file(&dir, file);
            assert_eq!(r.is_ok(), ok, "{file}");
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn support() {
        let mut m = manifest();
        assert!(m.support());

        m.platforms = vec![std::env::consts::OS.into()];
        assert!(m.support());

        let other = ["linux", "android", "windows"]
            .into_iter()
            .find(|p| *p != std::env::consts::OS)
            .unwrap();
        m.platforms = vec![other.into()];
        assert!(!m.support());
    }
}
