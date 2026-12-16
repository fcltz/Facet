use std::sync::Arc;

use crate::error::{AppError, AppResult};
use crate::paths::AppPaths;

pub trait SecretBox: Send + Sync {
    fn available(&self) -> bool;
    fn encrypt(&self, plain: &str) -> AppResult<Vec<u8>>;
    fn decrypt(&self, data: &[u8]) -> AppResult<String>;
    /// Decrypts secrets that may carry legacy AES-256-GCM associated data (AAD).
    fn decrypt_with_aad(&self, data: &[u8], aad: &[u8]) -> AppResult<String> {
        let _ = aad;
        self.decrypt(data)
    }
}

/// Deterministic XOR secret box for tests (`FACET_TEST_SECRETS=1`), byte-compatible with
/// `createTestSecretBox()` in the TypeScript codebase (`facet-test:` prefix + XOR `0x5a`).
#[derive(Debug, Default, Clone, Copy)]
pub struct TestSecretBox;

impl TestSecretBox {
    const PREFIX: &'static [u8] = b"facet-test:";
}

impl SecretBox for TestSecretBox {
    fn available(&self) -> bool {
        true
    }

    fn encrypt(&self, plain: &str) -> AppResult<Vec<u8>> {
        let mut out = Vec::with_capacity(Self::PREFIX.len() + plain.len());
        out.extend_from_slice(Self::PREFIX);
        out.extend(plain.as_bytes().iter().map(|b| b ^ 0x5a));
        Ok(out)
    }

    fn decrypt(&self, data: &[u8]) -> AppResult<String> {
        if data.len() < Self::PREFIX.len() || &data[..Self::PREFIX.len()] != Self::PREFIX {
            return Err(AppError::secret_unavailable("Segredo de teste inválido"));
        }
        let plain: Vec<u8> = data[Self::PREFIX.len()..]
            .iter()
            .map(|b| b ^ 0x5a)
            .collect();
        String::from_utf8(plain)
            .map_err(|_| AppError::secret_unavailable("Segredo de teste não é UTF-8 válido"))
    }
}

/// Creates the default `SecretBox` for the current platform and environment.
pub fn default_secret_box(paths: &AppPaths) -> Arc<dyn SecretBox> {
    if std::env::var("FACET_TEST_SECRETS").as_deref() == Ok("1") {
        return Arc::new(TestSecretBox);
    }
    #[cfg(windows)]
    {
        let _ = paths;
        Arc::new(windows_dpapi::DpapiSecretBox)
    }
    #[cfg(not(windows))]
    {
        Arc::new(unix_box::LinuxSecretBox::new(&paths.data_dir))
    }
}

#[cfg(windows)]
mod windows_dpapi {
    use super::*;
    use std::ptr;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    #[derive(Debug, Default, Clone, Copy)]
    pub struct DpapiSecretBox;

    impl SecretBox for DpapiSecretBox {
        fn available(&self) -> bool {
            true
        }

        fn encrypt(&self, plain: &str) -> AppResult<Vec<u8>> {
            let bytes = plain.as_bytes();
            let mut input = CRYPT_INTEGER_BLOB {
                cbData: bytes.len() as u32,
                pbData: bytes.as_ptr() as *mut u8,
            };
            let mut output = CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: ptr::null_mut(),
            };
            let ok = unsafe {
                CryptProtectData(
                    &mut input,
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            };
            if ok == 0 {
                return Err(AppError::secret_unavailable(
                    "DPAPI CryptProtectData falhou ao cifrar segredo",
                ));
            }
            let slice = unsafe {
                std::slice::from_raw_parts(output.pbData, output.cbData as usize)
            };
            let result = slice.to_vec();
            unsafe {
                LocalFree(output.pbData as *mut _);
            }
            Ok(result)
        }

        fn decrypt(&self, data: &[u8]) -> AppResult<String> {
            let mut input = CRYPT_INTEGER_BLOB {
                cbData: data.len() as u32,
                pbData: data.as_ptr() as *mut u8,
            };
            let mut output = CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: ptr::null_mut(),
            };
            let ok = unsafe {
                CryptUnprotectData(
                    &mut input,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            };
            if ok == 0 {
                return Err(AppError::secret_unavailable(
                    "DPAPI CryptUnprotectData falhou ao decifrar segredo",
                ));
            }
            let slice = unsafe {
                std::slice::from_raw_parts(output.pbData, output.cbData as usize)
            };
            let result = String::from_utf8(slice.to_vec())
                .map_err(|_| AppError::secret_unavailable("Segredo DPAPI não é UTF-8 válido"));
            unsafe {
                LocalFree(output.pbData as *mut _);
            }
            result
        }
    }
}

#[cfg(not(windows))]
pub use unix_box::LinuxSecretBox;

#[cfg(not(windows))]
mod unix_box {
    use super::*;
    use std::path::{Path, PathBuf};
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use aes_gcm::{Aes256Gcm, Key, Nonce};
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine as _;
    use rand::RngCore;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::process::{Command, Stdio};
    use std::sync::Mutex;

    /// Versioned AES-256-GCM prefix (`FCT1`) so payloads are distinguishable from DPAPI/Electron.
    const VERSION_PREFIX: &[u8] = b"FCT1";
    const NONCE_LEN: usize = 12;
    const TAG_LEN: usize = 16;

    pub struct LinuxSecretBox {
        legacy_key_file: PathBuf,
        key_file: PathBuf,
        cached_key: Mutex<Option<[u8; 32]>>,
    }

    impl LinuxSecretBox {
        pub fn new(data_dir: &Path) -> Self {
            Self {
                legacy_key_file: data_dir.join("secret.key"),
                key_file: data_dir.join(".facet.key"),
                cached_key: Mutex::new(None),
            }
        }

        fn load_or_create_key(&self) -> AppResult<[u8; 32]> {
            let mut guard = self
                .cached_key
                .lock()
                .map_err(|_| AppError::secret_unavailable("SecretBox mutex poisoned"))?;
            if let Some(key) = *guard {
                return Ok(key);
            }

            if let Some(key) = try_read_key_file(&self.legacy_key_file)? {
                *guard = Some(key);
                return Ok(key);
            }

            if let Some(key) = try_read_key_file(&self.key_file)? {
                *guard = Some(key);
                return Ok(key);
            }

            if let Some(key) = try_secret_tool_lookup() {
                *guard = Some(key);
                return Ok(key);
            }

            let mut key = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut key);

            if !try_secret_tool_store(&key) {
                write_key_file_0600(&self.key_file, &key)?;
            }

            *guard = Some(key);
            Ok(key)
        }
    }

    impl SecretBox for LinuxSecretBox {
        fn available(&self) -> bool {
            self.load_or_create_key().is_ok()
        }

        fn encrypt(&self, plain: &str) -> AppResult<Vec<u8>> {
            let key_bytes = self.load_or_create_key()?;
            let key = Key::<Aes256Gcm>::from_slice(&key_bytes);
            let cipher = Aes256Gcm::new(key);

            let mut nonce_bytes = [0u8; NONCE_LEN];
            rand::thread_rng().fill_bytes(&mut nonce_bytes);
            let nonce = Nonce::from_slice(&nonce_bytes);

            let ciphertext = cipher
                .encrypt(nonce, plain.as_bytes())
                .map_err(|_| AppError::secret_unavailable("Falha ao cifrar segredo com AES-256-GCM"))?;

            let mut out = Vec::with_capacity(VERSION_PREFIX.len() + NONCE_LEN + ciphertext.len());
            out.extend_from_slice(VERSION_PREFIX);
            out.extend_from_slice(&nonce_bytes);
            out.extend_from_slice(&ciphertext);
            Ok(out)
        }

        fn decrypt(&self, data: &[u8]) -> AppResult<String> {
            self.decrypt_with_aad(data, b"")
        }

        fn decrypt_with_aad(&self, data: &[u8], aad: &[u8]) -> AppResult<String> {
            let key_bytes = self.load_or_create_key()?;
            let key = Key::<Aes256Gcm>::from_slice(&key_bytes);
            let cipher = Aes256Gcm::new(key);

            let fct_header_len = VERSION_PREFIX.len() + NONCE_LEN;
            let plaintext = if data.len() >= fct_header_len + TAG_LEN
                && &data[..VERSION_PREFIX.len()] == VERSION_PREFIX
            {
                let nonce = Nonce::from_slice(&data[VERSION_PREFIX.len()..fct_header_len]);
                cipher
                    .decrypt(nonce, &data[fct_header_len..])
                    .map_err(|_| AppError::secret_unavailable("Falha ao decifrar segredo"))?
            } else if data.len() >= NONCE_LEN + TAG_LEN {
                // Legacy 0.3.3 format: [12-byte nonce][ciphertext][16-byte tag] with optional AAD.
                let nonce = Nonce::from_slice(&data[..NONCE_LEN]);
                let msg = &data[NONCE_LEN..];
                cipher
                    .decrypt(nonce, Payload { msg, aad })
                    .or_else(|err| {
                        if aad.is_empty() {
                            Err(err)
                        } else {
                            cipher.decrypt(nonce, Payload { msg, aad: b"" })
                        }
                    })
                    .map_err(|_| AppError::secret_unavailable("Falha ao decifrar segredo"))?
            } else {
                return Err(AppError::secret_unavailable(
                    "Formato de segredo incompatível ou corrompido",
                ));
            };

            String::from_utf8(plaintext)
                .map_err(|_| AppError::secret_unavailable("Segredo decifrado não é UTF-8 válido"))
        }
    }

    fn try_read_key_file(path: &Path) -> AppResult<Option<[u8; 32]>> {
        if !path.exists() {
            return Ok(None);
        }
        let raw_bytes = fs::read(path).map_err(|e| {
            AppError::secret_unavailable(format!("Erro ao ler arquivo de chave local: {e}"))
        })?;
        if raw_bytes.len() == 32 {
            let key: [u8; 32] = raw_bytes
                .try_into()
                .map_err(|_| AppError::secret_unavailable("Tamanho inválido da chave local"))?;
            return Ok(Some(key));
        }
        let raw = String::from_utf8(raw_bytes)
            .map_err(|_| AppError::secret_unavailable("Arquivo de chave local inválido"))?;
        let decoded = BASE64
            .decode(raw.trim())
            .map_err(|_| AppError::secret_unavailable("Arquivo de chave local inválido"))?;
        let key: [u8; 32] = decoded
            .try_into()
            .map_err(|_| AppError::secret_unavailable("Tamanho inválido da chave local"))?;
        Ok(Some(key))
    }

    fn write_key_file_0600(path: &Path, key: &[u8; 32]) -> AppResult<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let encoded = BASE64.encode(key);
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| AppError::secret_unavailable(format!("Erro ao gravar chave local: {e}")))?;
        file.write_all(encoded.as_bytes())?;
        file.sync_all()?;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        Ok(())
    }

    fn try_secret_tool_lookup() -> Option<[u8; 32]> {
        let output = Command::new("secret-tool")
            .args(["lookup", "application", "facet-desktop", "key", "master-key"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8(output.stdout).ok()?;
        let bytes = BASE64.decode(text.trim()).ok()?;
        bytes.try_into().ok()
    }

    fn try_secret_tool_store(key: &[u8; 32]) -> bool {
        let mut child = match Command::new("secret-tool")
            .args([
                "store",
                "--label=Facet Browsers Antidetect Master Key",
                "application",
                "facet-desktop",
                "key",
                "master-key",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return false,
        };
        if let Some(mut stdin) = child.stdin.take() {
            let encoded = BASE64.encode(key);
            if stdin.write_all(encoded.as_bytes()).is_err() {
                return false;
            }
        }
        child.wait().map(|s| s.success()).unwrap_or(false)
    }
}
