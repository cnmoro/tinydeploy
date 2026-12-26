//! Encrypted secrets, user accounts and API tokens.
//!
//! Every operation reads the files again, so changes made with the command line
//! are picked up by a running server without a restart.

use crate::util::{self, Context, FileLock, Result};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Viewer,
    Operator,
    Admin,
}

impl std::str::FromStr for Role {
    type Err = String;
    fn from_str(s: &str) -> Result<Role> {
        match s {
            "viewer" => Ok(Role::Viewer),
            "operator" => Ok(Role::Operator),
            "admin" => Ok(Role::Admin),
            _ => Err(format!("unknown role '{s}' (viewer, operator or admin)")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub hash: String,
    pub role: Role,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Token {
    pub digest: String,
    pub role: Role,
    pub created: u64,
}

#[derive(Debug, Clone)]
pub struct Vault {
    dir: PathBuf,
}

impl Vault {
    pub fn new(data_dir: impl Into<PathBuf>) -> Vault {
        Vault {
            dir: data_dir.into(),
        }
    }

    fn lock(&self) -> Result<FileLock> {
        FileLock::acquire(&self.dir.join("vault.lock"))
    }

    fn cipher(&self) -> Result<ChaCha20Poly1305> {
        let path = self.dir.join("master.key");
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.dir.join("secrets.enc").exists() {
                    return Err(format!(
                        "{} is missing; restore it from your backup",
                        path.display()
                    ));
                }
                let key = util::hex(&util::random_bytes::<32>());
                util::write_atomic(&path, key.as_bytes(), 0o600)?;
                key
            }
            Err(e) => return Err(format!("reading {}: {e}", path.display())),
        };
        let key = util::unhex(text.trim())
            .filter(|k| k.len() == 32)
            .ok_or("master.key is damaged")?;
        Ok(ChaCha20Poly1305::new(Key::from_slice(&key)))
    }

    pub fn secrets(&self) -> Result<BTreeMap<String, String>> {
        let data = match fs::read(self.dir.join("secrets.enc")) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(format!("reading secrets: {e}")),
        };
        if data.len() < 12 {
            return Err("secrets.enc is damaged".into());
        }
        let (nonce, body) = data.split_at(12);
        let plain = self
            .cipher()?
            .decrypt(Nonce::from_slice(nonce), body)
            .map_err(|_| "cannot decrypt secrets: master.key does not match".to_string())?;
        serde_json::from_slice(&plain).context("parsing secrets")
    }

    pub fn set_secret(&self, name: &str, value: Option<&str>) -> Result<bool> {
        if !name.split('/').all(util::valid_name) || name.split('/').count() > 2 {
            return Err(format!(
                "invalid secret name '{name}' (use NAME or project/NAME)"
            ));
        }
        let _lock = self.lock()?;
        let mut all = self.secrets()?;
        let existed = match value {
            Some(v) => all.insert(name.to_string(), v.to_string()).is_some(),
            None => all.remove(name).is_some(),
        };
        let nonce = util::random_bytes::<12>();
        let plain = serde_json::to_vec(&all).context("encoding secrets")?;
        let body = self
            .cipher()?
            .encrypt(Nonce::from_slice(&nonce), plain.as_slice())
            .map_err(|_| "encryption failed".to_string())?;
        let mut data = nonce.to_vec();
        data.extend(body);
        util::write_atomic(&self.dir.join("secrets.enc"), &data, 0o600)?;
        Ok(existed)
    }

    /// Resolves `secret:NAME`, `env:NAME` or a literal value.
    ///
    /// A job of project `p` finds `p/NAME` first and then `NAME`; it cannot read
    /// the secrets of another project.
    pub fn resolve(&self, value: &str, project: &str) -> Result<String> {
        if let Some(name) = value.strip_prefix("env:") {
            return std::env::var(name)
                .map_err(|_| format!("environment variable '{name}' is not set"));
        }
        let Some(name) = value.strip_prefix("secret:") else {
            return Ok(value.to_string());
        };
        if let Some((owner, _)) = name.split_once('/')
            && owner != project
        {
            return Err(format!("secret '{name}' belongs to another project"));
        }
        let all = self.secrets()?;
        all.get(&format!("{project}/{name}"))
            .or_else(|| all.get(name))
            .cloned()
            .ok_or_else(|| {
                format!("secret '{name}' is not set (run: tinydeploy secret set {name})")
            })
    }

    pub fn users(&self) -> Result<BTreeMap<String, User>> {
        util::read_json(&self.dir.join("users.json"))
    }

    pub fn set_user(&self, name: &str, password: &str, role: Option<Role>) -> Result<()> {
        if !util::valid_name(name) {
            return Err(format!("invalid user name '{name}'"));
        }
        if password.len() < 8 {
            return Err("the password needs at least 8 characters".into());
        }
        let salt =
            SaltString::encode_b64(&util::random_bytes::<16>()).map_err(|e| e.to_string())?;
        let hash = argon2::Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map_err(|e| e.to_string())?
            .to_string();
        let _lock = self.lock()?;
        let mut users = self.users()?;
        let role = role
            .or_else(|| users.get(name).map(|u| u.role))
            .unwrap_or(Role::Admin);
        users.insert(name.to_string(), User { hash, role });
        util::write_json(&self.dir.join("users.json"), &users)
    }

    pub fn remove_user(&self, name: &str) -> Result<bool> {
        let _lock = self.lock()?;
        let mut users = self.users()?;
        let existed = users.remove(name).is_some();
        util::write_json(&self.dir.join("users.json"), &users)?;
        Ok(existed)
    }

    pub fn check_password(&self, name: &str, password: &str) -> Option<Role> {
        let user = self.users().ok()?.remove(name)?;
        let hash = PasswordHash::new(&user.hash).ok()?;
        argon2::Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .ok()?;
        Some(user.role)
    }

    pub fn tokens(&self) -> Result<BTreeMap<String, Token>> {
        util::read_json(&self.dir.join("tokens.json"))
    }

    /// Creates an API token; only its digest is stored.
    pub fn create_token(&self, name: &str, role: Role) -> Result<String> {
        if !util::valid_name(name) {
            return Err(format!("invalid token name '{name}'"));
        }
        let _lock = self.lock()?;
        let mut tokens = self.tokens()?;
        if tokens.contains_key(name) {
            return Err(format!("token '{name}' already exists"));
        }
        let secret = format!("td_{}", util::random_token());
        tokens.insert(
            name.to_string(),
            Token {
                digest: digest(&secret),
                role,
                created: util::now(),
            },
        );
        util::write_json(&self.dir.join("tokens.json"), &tokens)?;
        Ok(secret)
    }

    pub fn remove_token(&self, name: &str) -> Result<bool> {
        let _lock = self.lock()?;
        let mut tokens = self.tokens()?;
        let existed = tokens.remove(name).is_some();
        util::write_json(&self.dir.join("tokens.json"), &tokens)?;
        Ok(existed)
    }

    pub fn check_token(&self, secret: &str) -> Option<(String, Role)> {
        let wanted = digest(secret);
        self.tokens()
            .ok()?
            .into_iter()
            .find(|(_, t)| util::ct_eq(t.digest.as_bytes(), wanted.as_bytes()))
            .map(|(name, t)| (name, t.role))
    }
}

fn digest(secret: &str) -> String {
    util::hex(&Sha256::digest(secret.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_users_and_tokens() {
        let dir = std::env::temp_dir().join(format!("td-vault-{}", util::random_token()));
        let v = Vault::new(&dir);
        v.set_secret("api", Some("global")).unwrap();
        v.set_secret("shop/api", Some("scoped")).unwrap();
        assert_eq!(v.resolve("secret:api", "shop").unwrap(), "scoped");
        assert_eq!(v.resolve("secret:api", "other").unwrap(), "global");
        assert!(v.resolve("secret:shop/api", "other").is_err());
        assert!(
            !String::from_utf8_lossy(&fs::read(dir.join("secrets.enc")).unwrap())
                .contains("scoped")
        );

        v.set_user("ana", "correct horse", Some(Role::Operator))
            .unwrap();
        assert_eq!(
            v.check_password("ana", "correct horse"),
            Some(Role::Operator)
        );
        assert_eq!(v.check_password("ana", "wrong horse"), None);

        let t = v.create_token("ci", Role::Viewer).unwrap();
        assert_eq!(v.check_token(&t), Some(("ci".into(), Role::Viewer)));
        assert_eq!(v.check_token("td_nope"), None);
        fs::remove_dir_all(dir).unwrap();
    }
}
