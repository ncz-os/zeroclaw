//! Operator-owned bearer credential references for SOP HTTP adapters.
use std::io::Read;
use std::path::PathBuf;

#[derive(Clone)]
pub enum BearerCredentialRef {
    Env(String),
    File(PathBuf),
    #[cfg(test)]
    TestToken(String),
}

impl std::fmt::Debug for BearerCredentialRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BearerCredentialRef([redacted])")
    }
}

impl BearerCredentialRef {
    pub fn from_config(env: Option<&str>, file: Option<&str>) -> Result<Self, String> {
        match (
            env.filter(|s| !s.trim().is_empty()),
            file.filter(|s| !s.trim().is_empty()),
        ) {
            (Some(name), None) => Ok(Self::Env(name.to_owned())),
            (None, Some(path)) => Ok(Self::File(PathBuf::from(path))),
            _ => Err(
                "configure exactly one bearer_token_env or bearer_token_file credential reference"
                    .into(),
            ),
        }
    }

    pub fn resolve(&self) -> Result<String, String> {
        let raw = match self {
            Self::Env(name) => std::env::var(name)
                .map_err(|_| format!("credential env reference {name} is missing or unreadable"))?,
            #[cfg(test)]
            Self::TestToken(value) => value.clone(),
            Self::File(path) => {
                let mut file = std::fs::File::open(path).map_err(|_| {
                    format!("credential file reference {} is unreadable", path.display())
                })?;
                let metadata = file.metadata().map_err(|_| {
                    format!("credential file reference {} is unreadable", path.display())
                })?;
                if !metadata.is_file() {
                    return Err(format!(
                        "credential file reference {} is not a regular file",
                        path.display()
                    ));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if metadata.permissions().mode() & 0o077 != 0 {
                        return Err(format!(
                            "credential file reference {} is group/world readable",
                            path.display()
                        ));
                    }
                }
                let mut content = String::new();
                file.read_to_string(&mut content).map_err(|_| {
                    format!("credential file reference {} is unreadable", path.display())
                })?;
                content
            }
        };
        let token = raw.trim();
        if token.is_empty() || token.contains(['\r', '\n']) {
            return Err(format!(
                "credential reference {} is empty or invalid",
                self.name()
            ));
        }
        Ok(token.to_owned())
    }

    fn name(&self) -> String {
        match self {
            Self::Env(name) => format!("env {name}"),
            Self::File(path) => format!("file {}", path.display()),
            #[cfg(test)]
            Self::TestToken(_) => "test token".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_empty_and_unreadable_references_refuse_without_secret() {
        assert!(BearerCredentialRef::from_config(None, None).is_err());
        let missing =
            BearerCredentialRef::Env(format!("DOCTOR_TEST_MISSING_{}", std::process::id()));
        assert!(missing.resolve().is_err());
        let path = std::env::temp_dir().join(format!("doctor-empty-{}", std::process::id()));
        std::fs::write(&path, "").unwrap();
        assert!(BearerCredentialRef::File(path.clone()).resolve().is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(BearerCredentialRef::File(path).resolve().is_err());
    }

    #[test]
    fn config_serialization_and_debug_hide_reference() {
        let canary = "CANARY_DOCTOR_TOKEN_2468";
        let config: zeroclaw_config::schema::SopHiveConfig =
            serde_json::from_value(serde_json::json!({"bearer_token_env":canary})).unwrap();
        assert!(!format!("{config:?}").contains(canary));
        assert!(!serde_json::to_string(&config).unwrap().contains(canary));
        let config: zeroclaw_config::schema::SopMnemosConfig =
            serde_json::from_value(serde_json::json!({"bearer_token_file":canary})).unwrap();
        assert!(!format!("{config:?}").contains(canary));
        assert!(!serde_json::to_string(&config).unwrap().contains(canary));
        let hive_error = super::super::hive::HttpHiveBusAdapter::new(
            &format!("http://{canary}@localhost"),
            std::time::Duration::from_secs(1),
        )
        .unwrap_err();
        let mnemos_error = super::super::mnemos::HttpMnemosAdapter::new(
            &format!("http://{canary}@localhost"),
            std::time::Duration::from_secs(1),
        )
        .unwrap_err();
        assert!(!hive_error.contains(canary));
        assert!(!mnemos_error.contains(canary));
    }
}
