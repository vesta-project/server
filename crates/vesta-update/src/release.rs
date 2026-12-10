use base64::Engine as _;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
pub mod official;

const MAX_MANIFEST: u64 = 16 * 1024;
const MAX_SIGNATURE: u64 = 256;
const SETUP_MAX: u64 = 64 * 1024 * 1024;
const FILE_MAX: u64 = 512 * 1024 * 1024;
const TOTAL_MAX: u64 = 1024 * 1024 * 1024;
const STREAM_CHUNK: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct Source {
    pub local: Option<PathBuf>,
    pub base_url: Option<String>,
    pub manifest_sha256: String,
    pub release_key: String,
    pub asset_prefix: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: u8,
    pub version: String,
    pub target: String,
    pub files: Vec<Artifact>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub name: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Debug)]
enum ArtifactSource {
    Local(PathBuf, String),
    Remote(String, String),
}

#[derive(Clone, Debug)]
pub struct Release {
    pub manifest: Manifest,
    verified_manifest: Manifest,
    manifest_hash: String,
    source: ArtifactSource,
    release_key: String,
    signed_manifest: Vec<u8>,
    manifest_signature: Vec<u8>,
}

pub fn update_bytes(source: &crate::UpdateSource) -> Result<(Vec<u8>, Vec<u8>), String> {
    let prefix = source.asset_prefix.as_deref().unwrap_or("");
    if !matches!(
        prefix,
        "" | "windows-x86_64-" | "linux-x86_64-" | "linux-aarch64-"
    ) {
        return Err("update_source_invalid".into());
    }
    match (&source.local, &source.base_url) {
        (Some(local), None) => {
            validate_local_directory(local)?;
            Ok((
                read_local_bounded(
                    &local.join(format!("{prefix}update.json")),
                    16384,
                    "update metadata unavailable",
                )?,
                read_local_bounded(
                    &local.join(format!("{prefix}update.sig")),
                    256,
                    "update signature unavailable",
                )?,
            ))
        }
        (None, Some(base)) => {
            validate_base_url(base)?;
            let agent = http_agent();
            Ok((
                fetch_bounded(
                    &agent,
                    &format!("{base}/{prefix}update.json"),
                    16384,
                    "update metadata download failed",
                )?,
                fetch_bounded(
                    &agent,
                    &format!("{base}/{prefix}update.sig"),
                    256,
                    "update signature download failed",
                )?,
            ))
        }
        _ => Err("update_source_invalid".into()),
    }
}

pub fn load(source: Source) -> Result<Release, String> {
    let prefix = source.asset_prefix.unwrap_or_default();
    if !matches!(
        prefix.as_str(),
        "" | "windows-x86_64-" | "linux-x86_64-" | "linux-aarch64-"
    ) {
        return Err("invalid asset prefix".into());
    }
    let pin = decode_hex_exact(&source.manifest_sha256, 32, "invalid manifest hash")?;
    let key = decode_hex_exact(&source.release_key, 32, "invalid release key")?;
    let (artifact_source, manifest_bytes, signature_bytes) = match (source.local, source.base_url) {
        (Some(local), None) => {
            validate_local_directory(&local)?;
            let manifest_path = local.join(format!("{prefix}manifest.json"));
            let signature_path = local.join(format!("{prefix}manifest.sig"));
            let manifest =
                read_local_bounded(&manifest_path, MAX_MANIFEST, "manifest unavailable")?;
            let signature =
                read_local_bounded(&signature_path, MAX_SIGNATURE, "signature unavailable")?;
            (
                ArtifactSource::Local(local, prefix.clone()),
                manifest,
                signature,
            )
        }
        (None, Some(base)) => {
            validate_base_url(&base)?;
            let agent = http_agent();
            let manifest_url = format!("{base}/{prefix}manifest.json");
            let signature_url = format!("{base}/{prefix}manifest.sig");
            let manifest = fetch_bounded(
                &agent,
                &manifest_url,
                MAX_MANIFEST,
                "manifest download failed",
            )?;
            let signature = fetch_bounded(
                &agent,
                &signature_url,
                MAX_SIGNATURE,
                "signature download failed",
            )?;
            (
                ArtifactSource::Remote(base, prefix.clone()),
                manifest,
                signature,
            )
        }
        _ => return Err("invalid source".into()),
    };

    verified_release(
        artifact_source,
        &prefix,
        manifest_bytes,
        signature_bytes,
        &pin,
        &key,
        None,
    )
}

fn verified_release(
    artifact_source: ArtifactSource,
    prefix: &str,
    manifest_bytes: Vec<u8>,
    signature_bytes: Vec<u8>,
    pin: &[u8],
    key: &[u8],
    expected_version: Option<&str>,
) -> Result<Release, String> {
    let manifest = verify_manifest_bytes(&manifest_bytes, &signature_bytes, pin, key)?;
    if expected_version.is_some_and(|version| manifest.version != version) {
        return Err("release version does not match selected tag".into());
    }
    if !prefix.is_empty() && prefix != format!("{}-", manifest.target) {
        return Err("asset prefix target mismatch".into());
    }
    Ok(Release {
        release_key: hex::encode(key),
        verified_manifest: manifest.clone(),
        manifest_hash: hex::encode(pin),
        manifest,
        source: artifact_source,
        signed_manifest: manifest_bytes,
        manifest_signature: signature_bytes,
    })
}

pub(crate) fn verify_manifest_bytes(
    manifest_bytes: &[u8],
    signature_bytes: &[u8],
    pin: &[u8],
    key: &[u8],
) -> Result<Manifest, String> {
    if manifest_bytes.len() as u64 > MAX_MANIFEST || signature_bytes.len() as u64 > MAX_SIGNATURE {
        return Err("invalid manifest".into());
    }
    let actual = Sha256::digest(manifest_bytes);
    if !constant_time_equal(&actual, pin) {
        return Err("manifest hash mismatch".into());
    }
    let signature = base64::engine::general_purpose::STANDARD
        .decode(
            signature_bytes
                .iter()
                .copied()
                .map(char::from)
                .collect::<String>()
                .trim(),
        )
        .map_err(|_| "invalid release signature".to_string())?;
    if signature.len() != 64 {
        return Err("invalid release signature".into());
    }
    UnparsedPublicKey::new(&ED25519, key)
        .verify(manifest_bytes, &signature)
        .map_err(|_| "release signature verification failed".to_string())?;

    let manifest: Manifest =
        serde_json::from_slice(manifest_bytes).map_err(|_| "invalid manifest".to_string())?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

impl Release {
    pub fn signed_manifest(&self) -> Result<(&[u8], &[u8]), String> {
        self.ensure_intact()?;
        Ok((&self.signed_manifest, &self.manifest_signature))
    }
    pub fn verified_update_metadata(&self, now: i64) -> Result<crate::Metadata, String> {
        self.ensure_intact()?;
        let (bytes, sig) = update_bytes(&self.update_source())?;
        let candidate: crate::Metadata =
            serde_json::from_slice(&bytes).map_err(|_| "update_metadata_invalid")?;
        let trust = crate::Trust::new(self.release_key(), &candidate.channel, now)?;
        let (metadata, _) = crate::metadata::verify(&trust, &bytes, &sig, now)?;
        if metadata.manifest_sha256 != self.manifest_hash()
            || metadata.version != self.manifest.version
            || metadata.target != self.manifest.target
        {
            return Err("update_manifest_mismatch".into());
        }
        Ok(metadata)
    }
    pub fn update_source(&self) -> crate::UpdateSource {
        match &self.source {
            ArtifactSource::Local(path, prefix) => crate::UpdateSource {
                local: Some(path.clone()),
                base_url: None,
                asset_prefix: Some(prefix.clone()),
            },
            ArtifactSource::Remote(base, prefix) => crate::UpdateSource {
                local: None,
                base_url: Some(base.clone()),
                asset_prefix: Some(prefix.clone()),
            },
        }
    }
    /// Older setup-only bundles have no update descriptor. Any present descriptor
    /// must be verified before its pin/floor can be persisted.
    pub fn update_metadata_present(&self) -> Result<bool, String> {
        self.ensure_intact()?;
        match &self.source {
            ArtifactSource::Local(path, prefix) => {
                match fs::symlink_metadata(path.join(format!("{prefix}update.json"))) {
                    Ok(_) => Ok(true),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                    Err(_) => Err("update metadata unavailable".into()),
                }
            }
            ArtifactSource::Remote(base, prefix) => {
                let response =
                    download_response(&http_agent(), &format!("{base}/{prefix}update.json"))?;
                match response.status().as_u16() {
                    200 => Ok(true),
                    404 => Ok(false),
                    _ => Err("update metadata unavailable".into()),
                }
            }
        }
    }
    pub fn release_key(&self) -> &str {
        &self.release_key
    }
    pub fn manifest_hash(&self) -> &str {
        &self.manifest_hash
    }
    pub fn ensure_intact(&self) -> Result<(), String> {
        if self.manifest != self.verified_manifest {
            return Err("release changed after signature verification".into());
        }
        Ok(())
    }
    pub fn install(
        &self,
        root: &Path,
        progress: &mut dyn FnMut(&str, u64, u64),
    ) -> Result<(), String> {
        self.ensure_intact()?;
        validate_existing_path_chain(root)?;
        let bin = root.join("bin");
        match fs::create_dir(&bin) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err("install directory unavailable".into()),
        }
        validate_existing_path_chain(&bin)?;
        if !fs::metadata(&bin)
            .map_err(|_| "install directory unavailable")?
            .is_dir()
        {
            return Err("install directory unavailable".into());
        }
        for artifact in &self.manifest.files {
            let destination = bin.join(&artifact.name);
            match fs::symlink_metadata(&destination) {
                Ok(meta) => {
                    if is_link_or_reparse(&meta) || !meta.is_file() {
                        return Err("destination exists and is not a regular file".into());
                    }
                    let (hash, size) = hash_file(&destination, artifact.size)?;
                    if size == artifact.size && hex::encode(hash) == artifact.sha256 {
                        continue;
                    }
                    return Err("destination already exists with different contents".into());
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err("destination cannot be inspected".into()),
            }

            let (mut input, response_guard): (
                Box<dyn Read>,
                Option<ureq::http::Response<ureq::Body>>,
            ) = match &self.source {
                ArtifactSource::Local(directory, prefix) => {
                    let path = directory.join(format!("{prefix}{}", artifact.name));
                    validate_local_file(&path, directory)?;
                    let file = File::open(&path).map_err(|_| "artifact unavailable")?;
                    (Box::new(file), None)
                }
                ArtifactSource::Remote(base, prefix) => {
                    let url = format!("{base}/{prefix}{}", artifact.name);
                    let response = download_response(&http_agent(), &url)
                        .map_err(|_| "artifact download failed")?;
                    if response.status() != 200 {
                        return Err("artifact download failed".into());
                    }
                    (Box::new(std::io::empty()), Some(response))
                }
            };
            let (temp_path, mut output) = create_temp(&destination)?;
            let copy_result = if let Some(mut response) = response_guard {
                copy_response_artifact(response.body_mut(), &mut output, artifact, progress)
            } else {
                copy_artifact(&mut input, &mut output, artifact, progress)
            };
            let result = copy_result.and_then(|_| {
                output
                    .sync_all()
                    .map_err(|_| "artifact sync failed".to_string())?;
                drop(output);
                set_executable(&temp_path)?;
                match fs::hard_link(&temp_path, &destination) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        return Err("destination already exists".into());
                    }
                    Err(_) => return Err("artifact publish failed".into()),
                }
                fs::remove_file(&temp_path).map_err(|_| "temporary cleanup failed".to_string())?;
                sync_directory(&bin)?;
                Ok(())
            });
            if result.is_err() {
                let _ = fs::remove_file(&temp_path);
            }
            result?;
        }
        Ok(())
    }
}

fn validate_manifest(manifest: &Manifest) -> Result<(), String> {
    if manifest.schema != 1
        || manifest.version.is_empty()
        || manifest.version.len() > 64
        || !manifest
            .version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    {
        return Err("invalid manifest version or schema".into());
    }
    let target = crate::target()?;
    if manifest.target != target {
        return Err("release target does not match this platform".into());
    }
    if !valid_artifact_list(target, &manifest.files) {
        return Err("manifest artifact list is invalid".into());
    }
    let mut total = 0u64;
    for (i, file) in manifest.files.iter().enumerate() {
        decode_hex_exact(&file.sha256, 32, "invalid artifact hash")?;
        let limit = if i == 0 { SETUP_MAX } else { FILE_MAX };
        if file.size == 0 || file.size > limit {
            return Err("artifact size is invalid".into());
        }
        total = total
            .checked_add(file.size)
            .ok_or("artifact sizes overflow")?;
    }
    if total > TOTAL_MAX {
        return Err("release is too large".into());
    }
    Ok(())
}

fn valid_artifact_list(target: &str, files: &[Artifact]) -> bool {
    let expected: &[&str] = match target {
        "windows-x86_64" => &[
            "vesta-setup.exe",
            "vesta-agent.exe",
            "vesta-supervisor.exe",
            "vesta.exe",
            "vesta-updater.exe",
        ],
        "linux-x86_64" => &[
            "vesta-setup",
            "vesta-agent",
            "vesta-supervisor",
            "vesta",
            "vesta-updater",
            "vesta-sandbox-exec",
        ],
        "linux-aarch64" => &[
            "vesta-setup",
            "vesta-agent",
            "vesta-supervisor",
            "vesta",
            "vesta-updater",
        ],
        _ => return false,
    };
    // Preserve the historical prefixes and accept exactly one Linux x86_64 extension.
    (3..=expected.len()).contains(&files.len())
        && files
            .iter()
            .zip(expected)
            .all(|(file, name)| file.name == *name)
}

fn decode_hex_exact(value: &str, bytes: usize, error: &'static str) -> Result<Vec<u8>, String> {
    if value.len() != bytes * 2 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(error.into());
    }
    hex::decode(value).map_err(|_| error.into())
}

pub(crate) fn validate_base_url(value: &str) -> Result<(), String> {
    if !value.starts_with("https://")
        || value.contains('?')
        || value.contains('#')
        || value.contains('@')
        || value.ends_with('/')
    {
        return Err("invalid HTTPS release URL".into());
    }
    let authority_path = &value[8..];
    let authority_end = authority_path.find('/').unwrap_or(authority_path.len());
    let authority = &authority_path[..authority_end];
    if authority.is_empty() {
        return Err("invalid HTTPS release URL".into());
    }
    let uri: ureq::http::Uri = value
        .parse()
        .map_err(|_| "invalid HTTPS release URL".to_string())?;
    if uri.scheme_str() != Some("https") || uri.authority().is_none() || uri.path().contains("..") {
        return Err("invalid HTTPS release URL".into());
    }
    Ok(())
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(60)))
        .build()
        .into()
}

fn fetch_bounded(
    agent: &ureq::Agent,
    url: &str,
    max: u64,
    error: &'static str,
) -> Result<Vec<u8>, String> {
    let mut response = download_response(agent, url).map_err(|_| error.to_string())?;
    if response.status() != 200 {
        return Err(error.into());
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(max)
        .read_to_vec()
        .map_err(|_| error.to_string())?;
    if bytes.len() as u64 > max {
        return Err(error.into());
    }
    Ok(bytes)
}

fn redirected_url(current: &url::Url, location: &str) -> Result<url::Url, String> {
    let next = current
        .join(location)
        .map_err(|_| "invalid release redirect")?;
    // CDN signatures commonly use a query. The initial operator URL is still
    // clean, while bounded redirects may have a query; payload hashes/signatures
    // remain required. Never forward credentials or downgrade to plaintext.
    if next.scheme() != "https"
        || !next.username().is_empty()
        || next.password().is_some()
        || next.fragment().is_some()
        || next.as_str().len() > 8192
    {
        return Err("invalid release redirect".into());
    }
    Ok(next)
}
fn download_response(
    agent: &ureq::Agent,
    url: &str,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let mut current = url::Url::parse(url).map_err(|_| "invalid release URL")?;
    for redirects in 0..=5 {
        let response = agent
            .get(current.as_str())
            .call()
            .map_err(|_| "release download failed")?;
        if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            if redirects == 5 {
                return Err("too many release redirects".into());
            }
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or("release redirect missing location")?;
            current = redirected_url(&current, location)?;
        } else {
            return Ok(response);
        }
    }
    Err("too many release redirects".into())
}

fn read_local_bounded(path: &Path, max: u64, error: &'static str) -> Result<Vec<u8>, String> {
    validate_existing_path_chain(path)?;
    let meta = fs::symlink_metadata(path).map_err(|_| error.to_string())?;
    if is_link_or_reparse(&meta) || !meta.is_file() || meta.len() > max {
        return Err(error.into());
    }
    let file = File::open(path).map_err(|_| error.to_string())?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| error.to_string())?;
    if bytes.len() as u64 > max {
        return Err(error.into());
    }
    Ok(bytes)
}

pub(crate) fn validate_local_directory(path: &Path) -> Result<(), String> {
    validate_existing_path_chain(path)?;
    if !fs::metadata(path)
        .map_err(|_| "local release directory unavailable")?
        .is_dir()
    {
        return Err("local release directory unavailable".into());
    }
    Ok(())
}

fn validate_local_file(path: &Path, base: &Path) -> Result<(), String> {
    validate_existing_path_chain(base)?;
    let meta = fs::symlink_metadata(path).map_err(|_| "artifact unavailable")?;
    if is_link_or_reparse(&meta) || !meta.is_file() || meta.len() == 0 {
        return Err("artifact unavailable".into());
    }
    Ok(())
}

fn validate_existing_path_chain(path: &Path) -> Result<(), String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|_| "path unavailable")?
            .join(path)
    };
    let mut current = PathBuf::new();
    for component in absolute.components() {
        match component {
            // An extended Windows prefix is not itself an openable path.
            // Inspect its root on the next component, then every child.
            Component::Prefix(p) => {
                current.push(p.as_os_str());
                continue;
            }
            Component::RootDir => current.push(component.as_os_str()),
            Component::CurDir => continue,
            Component::ParentDir => return Err("path contains parent traversal".into()),
            Component::Normal(part) => current.push(part),
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) if is_link_or_reparse(&meta) => {
                return Err("path contains a link or reparse point".into());
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err("path unavailable".into());
            }
            Err(_) => return Err("path unavailable".into()),
        }
    }
    Ok(())
}

fn is_link_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        return meta.file_attributes() & 0x400 != 0;
    }
    #[allow(unreachable_code)]
    false
}

fn hash_file(path: &Path, expected_size: u64) -> Result<(Vec<u8>, u64), String> {
    let mut file = File::open(path).map_err(|_| "existing file cannot be read")?;
    if file
        .metadata()
        .map_err(|_| "existing file cannot be inspected")?
        .len()
        != expected_size
    {
        return Err("existing artifact size mismatch".into());
    }
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; STREAM_CHUNK];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|_| "existing file cannot be read")?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > expected_size {
            return Err("existing artifact size mismatch".into());
        }
        hasher.update(&buffer[..n]);
    }
    Ok((hasher.finalize().to_vec(), total))
}

fn create_temp(destination: &Path) -> Result<(PathBuf, File), String> {
    for attempt in 0..32u32 {
        let name = format!(
            ".vesta-setup-{}-{}-{attempt}.tmp",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let path = destination
            .parent()
            .ok_or("invalid install destination")?
            .join(name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err("could not create temporary artifact".into()),
        }
    }
    Err("could not create temporary artifact".into())
}

static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn copy_response_artifact(
    body: &mut ureq::Body,
    output: &mut File,
    artifact: &Artifact,
    progress: &mut dyn FnMut(&str, u64, u64),
) -> Result<(), String> {
    // ureq errors on a read at the limit, even when the next byte is EOF.
    // Admit one probe byte; copy_artifact still refuses to write beyond the
    // signed size and requires exact size/hash before publishing the file.
    let probe_limit = artifact.size.checked_add(1).ok_or("artifact too large")?;
    copy_artifact(
        body.with_config().limit(probe_limit).reader(),
        output,
        artifact,
        progress,
    )
}

fn copy_artifact(
    mut reader: impl Read,
    output: &mut File,
    artifact: &Artifact,
    progress: &mut dyn FnMut(&str, u64, u64),
) -> Result<(), String> {
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; STREAM_CHUNK];
    loop {
        let n = reader.read(&mut buffer).map_err(|error| {
            format!("artifact read failed: {} ({})", artifact.name, error.kind())
        })?;
        if n == 0 {
            break;
        }
        total = total.checked_add(n as u64).ok_or("artifact too large")?;
        if total > artifact.size {
            return Err("artifact size mismatch".into());
        }
        output
            .write_all(&buffer[..n])
            .map_err(|_| "artifact write failed")?;
        hasher.update(&buffer[..n]);
        progress(&artifact.name, total, artifact.size);
    }
    if total != artifact.size || hex::encode(hasher.finalize()) != artifact.sha256 {
        return Err("artifact verification failed".into());
    }
    Ok(())
}

fn set_executable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|_| "artifact permission update failed".to_owned())?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn sync_directory(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        File::open(path)
            .and_then(|f| f.sync_all())
            .map_err(|_| "install directory sync failed".to_owned())?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

#[cfg(test)]
mod redirect_tests {
    use super::*;
    #[test]
    fn sandbox_helper_extends_only_the_exact_linux_x86_64_artifact_list() {
        let mut files: Vec<_> = [
            "vesta-setup",
            "vesta-agent",
            "vesta-supervisor",
            "vesta",
            "vesta-updater",
            "vesta-sandbox-exec",
        ]
        .into_iter()
        .map(|name| Artifact {
            name: name.into(),
            size: 1,
            sha256: "0".repeat(64),
        })
        .collect();
        for length in 3..=5 {
            assert!(valid_artifact_list("linux-x86_64", &files[..length]));
            assert!(valid_artifact_list("linux-aarch64", &files[..length]));
        }
        assert!(valid_artifact_list("linux-x86_64", &files));
        assert!(!valid_artifact_list("linux-aarch64", &files));
        assert!(!valid_artifact_list("windows-x86_64", &files));
        files.swap(4, 5);
        assert!(!valid_artifact_list("linux-x86_64", &files));
        assert!(!valid_artifact_list("linux-x86_64", &files[..5]));
    }
    #[test]
    #[ignore = "opt-in bounded signed public artifact download; never executes binaries"]
    fn public_signed_artifact_copy_smoke() {
        assert_eq!(
            std::env::var("VESTA_PUBLIC_RELEASE_SMOKE").as_deref(),
            Ok("1")
        );
        let catalog = official::catalog().unwrap();
        let tag = official::latest(&catalog, true).unwrap();
        let release = official::load(
            tag,
            include_str!("../../../scripts/bootstrap/release-public-key.txt").trim(),
        )
        .unwrap();
        let artifact = release
            .manifest
            .files
            .iter()
            .min_by_key(|a| a.size)
            .unwrap();
        assert!(
            artifact.size <= 16 * 1024 * 1024,
            "public smoke fixture exceeds its 16MiB test budget"
        );
        let ArtifactSource::Remote(base, prefix) = &release.source else {
            panic!("expected public remote")
        };
        let mut response =
            download_response(&http_agent(), &format!("{base}/{prefix}{}", artifact.name)).unwrap();
        assert_eq!(response.status(), 200);
        let mut output = tempfile::tempfile().unwrap();
        copy_response_artifact(
            response.body_mut(),
            &mut output,
            artifact,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(output.metadata().unwrap().len(), artifact.size);
        eprintln!(
            "Verified {tag}/{}: {} bytes, signed hash checked; never executed",
            artifact.name, artifact.size
        );
    }
    #[test]
    fn remote_artifact_exact_eof_and_invalid_bodies() {
        let bytes = b"verified fixture artifact";
        let artifact = Artifact {
            name: "vesta-agent".into(),
            size: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(bytes)),
        };
        for payload in [
            bytes.to_vec(),
            bytes[..3].to_vec(),
            [bytes.as_slice(), b"extra"].concat(),
            vec![b'x'; bytes.len()],
        ] {
            let mut body = ureq::Body::builder().reader(std::io::Cursor::new(payload.clone()));
            let mut out = tempfile::tempfile().unwrap();
            let result = copy_response_artifact(&mut body, &mut out, &artifact, &mut |_, _, _| {});
            assert_eq!(result.is_ok(), payload == bytes, "{result:?}");
            assert!(out.metadata().unwrap().len() <= artifact.size);
        }
    }
    #[test]
    fn release_redirects_allow_https_cdn_signatures_but_not_downgrades_or_credentials() {
        let from =
            url::Url::parse("https://github.com/owner/repo/releases/download/tag/file").unwrap();
        assert_eq!(
            redirected_url(
                &from,
                "https://release-assets.githubusercontent.com/blob?sig=example"
            )
            .unwrap()
            .query(),
            Some("sig=example")
        );
        assert_eq!(redirected_url(&from, "/other").unwrap().scheme(), "https");
        for location in [
            "http://cdn.invalid/blob",
            "https://user:secret@cdn.invalid/blob",
            "https://cdn.invalid/blob#fragment",
            "file:///tmp/file",
        ] {
            assert!(redirected_url(&from, location).is_err());
        }
    }
}
