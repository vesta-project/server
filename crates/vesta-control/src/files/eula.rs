//! Explicit EULA consent, persisted through the ordinary recoverable file journal.
use super::*;
use serde_json::{Value, json};
/// The EULA revision while there is no `eula.txt`.
pub const EULA_ABSENT: &str = "absent";
impl FileBrowser {
    pub fn eula(&self, subject: &Subject) -> Result<bool> {
        self.check_global_authority(subject, Capability::ConfigView)?;
        let path = RelativePath::parse("eula.txt")?;
        match self.read(subject, &path, 8192) {
            Ok(file) => Ok(accepted(file.bytes())),
            Err(FileError::NotFound) => Ok(false),
            Err(error) => Err(error),
        }
    }
    /// The EULA document: whether `eula.txt` says `eula=true`, and its
    /// revision (the file's SHA-256, or [`EULA_ABSENT`] without a file).
    pub fn eula_document(&self, subject: &Subject) -> Result<(bool, String)> {
        self.check_global_authority(subject, Capability::ConfigView)?;
        let path = RelativePath::parse("eula.txt")?;
        match self.read(subject, &path, 8192) {
            Ok(file) => Ok((accepted(file.bytes()), file.sha256().into())),
            Err(FileError::NotFound) => Ok((false, EULA_ABSENT.into())),
            Err(error) => Err(error),
        }
    }
    pub fn set_eula(&self, subject: &Subject, key: &str, accepted: bool) -> Result<Value> {
        self.write_eula(subject, key, accepted, None)
    }
    /// The v1 `PUT eula`: writes only over the revision the caller read
    /// (`Conflict(Some(current))` otherwise). The answer is never implied:
    /// `accepted` is exactly what the caller sent.
    pub fn set_eula_if(
        &self,
        subject: &Subject,
        key: &str,
        accepted: bool,
        expected: &str,
    ) -> Result<Value> {
        self.write_eula(subject, key, accepted, Some(expected))
    }
    fn write_eula(
        &self,
        subject: &Subject,
        key: &str,
        accepted: bool,
        expected: Option<&str>,
    ) -> Result<Value> {
        self.check_global_authority(subject, Capability::ConfigEdit)?;
        let path = RelativePath::parse("eula.txt")?;
        self.for_remote().execute_remote(
            subject,
            key,
            match expected {
                None => json!(["eula", accepted]),
                Some(expected) => json!(["eula", accepted, expected]),
            },
            || Ok(vec![(Capability::ConfigEdit.id().into(), String::new())]),
            |files| {
                let mut files = files.clone();
                files.remote_outcome = Some(json!({"accepted": accepted}));
                let condition = match files.read(subject, &path, 8192) {
                    Ok(file) => WritePrecondition::Matches(file.sha256().into()),
                    Err(FileError::NotFound) => WritePrecondition::Absent,
                    Err(error) => return Err(error),
                };
                if let Some(expected) = expected {
                    let current = match &condition {
                        WritePrecondition::Matches(sha) => sha.as_str(),
                        _ => EULA_ABSENT,
                    };
                    if current != expected {
                        return Err(FileError::Conflict(Some(current.into())));
                    }
                }
                let bytes =
                    format!("# Minecraft EULA: https://aka.ms/MinecraftEULA\neula={accepted}\n");
                files.write(subject, &path, &condition, bytes.as_bytes())?;
                Ok(json!({"accepted": accepted}))
            },
        )
    }
}
fn accepted(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.starts_with('#') || line.starts_with('!') {
                return None;
            }
            let (key, value) = line.split_once('=')?;
            (key.trim() == "eula").then(|| value.trim() == "true")
        })
        .next_back()
        .unwrap_or(false)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_true_only_and_last_setting_wins() {
        assert!(!accepted(b"# eula=true\neula=false\n"));
        assert!(accepted(b"# EULA\neula = true\n"));
        assert!(!accepted(b"eula=true\neula=false\n"));
        assert!(!accepted(b""));
    }
}
