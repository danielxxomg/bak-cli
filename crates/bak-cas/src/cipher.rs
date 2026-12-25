//! `age` 0.13.0 implementation of [`bak_core::BundleCipher`].
//!
//! Uses hybrid post-quantum `mlkem768x25519` ([`age::pq`]) for recipient-based
//! encryption, supports passphrase encryption via `scrypt`, and decrypts both
//! post-quantum (`AGE-SECRET-KEY-PQ-1...`) and legacy classic X25519
//! (`AGE-SECRET-KEY-1...`) identities as well as binary and ASCII-armored streams.

use std::io::{self, Cursor, Read, Write};
use std::iter;

use age::armor::{ArmoredReader, ArmoredWriter, Format};
use age::secrecy::{ExposeSecret, SecretString};
use age::stream::StreamWriter;
use age::{Decryptor, Encryptor, Identity, IdentityFile, Recipient, pq, scrypt};
use bak_core::{BundleCipher, CipherError, DecryptionSpec, EncryptionSpec, SecretBytes};

const MIN_SCRYPT_WORK_FACTOR: u8 = 1;
const MAX_SCRYPT_WORK_FACTOR: u8 = 22;

/// Generates a hybrid post-quantum (`mlkem768x25519`) `age` keypair.
///
/// Returns `(zeroized_identity_bytes, public_recipient_bech32)`.
#[must_use]
pub fn generate_pq_keypair() -> (SecretBytes, String) {
    let identity = pq::Identity::generate();
    let recipient = identity.to_public().to_string();
    let serialized = identity.to_string();
    let secret = SecretBytes::new(serialized.expose_secret().as_bytes().to_vec());
    (secret, recipient)
}

/// Concrete [`BundleCipher`] backed by `age 0.13.0`.
///
/// # Finalization Note
///
/// Direct callers using [`AgeCipher`] should prefer
/// [`AgeCipher::encrypt_writer_checked`] and call [`AgeEncryptWriter::finish`]
/// so STREAM trailer, ASCII armor footer, and sink write errors are returned
/// explicitly. Because [`BundleCipher::encrypt_writer`] returns
/// `Box<dyn Write + 'a>`, that trait path finalizes on drop as a fallback;
/// callers on the trait path must inspect their sink's error state after
/// dropping the writer. Calling [`Write::flush`] mid-stream flushes buffered
/// bytes without closing the encrypted stream prematurely.
#[derive(Debug, Clone, Copy, Default)]
pub struct AgeCipher {
    armored: bool,
    scrypt_work_factor: Option<u8>,
    max_scrypt_work_factor: Option<u8>,
}

impl AgeCipher {
    /// Creates a binary-format `age` cipher using library-default `scrypt` parameters.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            armored: false,
            scrypt_work_factor: None,
            max_scrypt_work_factor: None,
        }
    }

    /// Creates an ASCII-armored `age` cipher using library-default `scrypt` parameters.
    #[must_use]
    pub const fn armored() -> Self {
        Self {
            armored: true,
            scrypt_work_factor: None,
            max_scrypt_work_factor: None,
        }
    }

    /// Enables or disables ASCII armoring on encryption.
    #[must_use]
    pub const fn with_armor(mut self, armored: bool) -> Self {
        self.armored = armored;
        self
    }

    /// Overrides the `scrypt` work factor (`log_n` in `1..=22`) used when encrypting with a passphrase.
    #[must_use]
    pub const fn with_scrypt_work_factor(mut self, log_n: u8) -> Self {
        self.scrypt_work_factor = Some(log_n);
        self
    }

    /// Overrides the maximum accepted `scrypt` work factor when decrypting with a passphrase.
    #[must_use]
    pub const fn with_max_scrypt_work_factor(mut self, max_log_n: u8) -> Self {
        self.max_scrypt_work_factor = Some(max_log_n);
        self
    }

    /// Wraps `out` in an [`AgeEncryptWriter`] with explicit error-returning finalization.
    ///
    /// # Errors
    ///
    /// Returns [`CipherError`] if `spec` is invalid or writing the `age` header fails.
    pub fn encrypt_writer_checked<'a>(
        &self,
        out: &'a mut dyn Write,
        spec: &EncryptionSpec,
    ) -> Result<AgeEncryptWriter<'a>, CipherError> {
        let encryptor = build_encryptor(spec, self.scrypt_work_factor)?;
        let format = if self.armored {
            Format::AsciiArmor
        } else {
            Format::Binary
        };
        let armored = ArmoredWriter::wrap_output(out, format).map_err(|_| CipherError::Io {
            context: "failed to initialize age output framing".to_owned(),
        })?;
        let stream = encryptor
            .wrap_output(armored)
            .map_err(|_| CipherError::Io {
                context: "failed to write age encryption header".to_owned(),
            })?;
        Ok(AgeEncryptWriter {
            inner: Some(stream),
        })
    }
}

impl BundleCipher for AgeCipher {
    fn encrypt_writer<'a>(
        &self,
        out: &'a mut dyn Write,
        spec: &EncryptionSpec,
    ) -> Result<Box<dyn Write + 'a>, CipherError> {
        Ok(Box::new(self.encrypt_writer_checked(out, spec)?))
    }

    fn decrypt_reader<'a>(
        &self,
        input: &'a mut dyn Read,
        spec: &DecryptionSpec,
    ) -> Result<Box<dyn Read + 'a>, CipherError> {
        let armored = ArmoredReader::new(input);
        let decryptor = Decryptor::new(armored).map_err(|_| CipherError::AuthenticationFailed)?;

        match spec {
            DecryptionSpec::Identity(secret) => {
                let identities = parse_identities(secret)?;
                let reader = decryptor
                    .decrypt(identities.iter().map(|id| id.as_ref() as &dyn Identity))
                    .map_err(|_| CipherError::AuthenticationFailed)?;
                Ok(Box::new(reader))
            }
            DecryptionSpec::Passphrase(secret) => {
                let pass = parse_passphrase(secret)?;
                let mut identity = scrypt::Identity::new(pass);
                if let Some(max_wf) = self.max_scrypt_work_factor {
                    identity.set_max_work_factor(max_wf);
                }
                let reader = decryptor
                    .decrypt(iter::once(&identity as &dyn Identity))
                    .map_err(|_| CipherError::AuthenticationFailed)?;
                Ok(Box::new(reader))
            }
        }
    }
}

/// Streaming `age` encrypting writer supporting explicit error-returning finalization.
///
/// Call [`Self::finish`] after writing all plaintext bytes to surface any STREAM
/// trailer, armor footer, or underlying sink write error. Dropping without calling
/// [`Self::finish`] performs best-effort finalization because [`Drop`] cannot
/// return a `Result`.
pub struct AgeEncryptWriter<'a> {
    inner: Option<StreamWriter<ArmoredWriter<&'a mut dyn Write>>>,
}

impl AgeEncryptWriter<'_> {
    /// Finalizes the `age` STREAM trailer and optional ASCII armor footer.
    ///
    /// # Errors
    ///
    /// Returns [`CipherError::Io`] if finalizing or flushing the underlying sink fails.
    pub fn finish(mut self) -> Result<(), CipherError> {
        self.finish_inner()
    }

    fn finish_inner(&mut self) -> Result<(), CipherError> {
        let Some(writer) = self.inner.take() else {
            return Ok(());
        };
        writer
            .finish()
            .and_then(ArmoredWriter::finish)
            .map(|_| ())
            .map_err(|_| CipherError::Io {
                context: "failed finalizing age encrypted stream".to_owned(),
            })
    }
}

impl Write for AgeEncryptWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(writer) = self.inner.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "age writer already finalized",
            ));
        };
        writer.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let Some(writer) = self.inner.as_mut() else {
            return Ok(());
        };
        writer.flush()
    }
}

impl Drop for AgeEncryptWriter<'_> {
    fn drop(&mut self) {
        // Fallback only for callers dropping through `Box<dyn Write>` (`BundleCipher`).
        // Checked callers use `AgeEncryptWriter::finish`.
        let _ = self.finish_inner();
    }
}

fn build_encryptor(
    spec: &EncryptionSpec,
    scrypt_work_factor: Option<u8>,
) -> Result<Encryptor, CipherError> {
    match spec {
        EncryptionSpec::Recipient(raw) => {
            // `age 0.13.0` with `legacy-decrypt` (without `legacy`) enables hybrid PQ
            // `mlkem768x25519` (`age1pq1...`) for encryption and keeps X25519 for decryption.
            let recipient: pq::Recipient = raw
                .trim()
                .parse()
                .map_err(|_| CipherError::InvalidRecipient)?;
            Encryptor::with_recipients(iter::once(&recipient as &dyn Recipient)).map_err(|_| {
                CipherError::Io {
                    context: "failed to initialize recipient encryptor".to_owned(),
                }
            })
        }
        EncryptionSpec::Passphrase(secret) => {
            let pass = parse_passphrase(secret)?;
            let mut recipient = scrypt::Recipient::new(pass);
            if let Some(log_n) = scrypt_work_factor {
                if !(MIN_SCRYPT_WORK_FACTOR..=MAX_SCRYPT_WORK_FACTOR).contains(&log_n) {
                    return Err(CipherError::Io {
                        context: "scrypt work factor out of supported range".to_owned(),
                    });
                }
                recipient.set_work_factor(log_n);
            }
            Encryptor::with_recipients(iter::once(&recipient as &dyn Recipient)).map_err(|_| {
                CipherError::Io {
                    context: "failed to initialize passphrase encryptor".to_owned(),
                }
            })
        }
    }
}

fn parse_passphrase(secret: &SecretBytes) -> Result<SecretString, CipherError> {
    if secret.is_empty() {
        return Err(CipherError::Io {
            context: "passphrase must not be empty".to_owned(),
        });
    }
    let text = std::str::from_utf8(secret.as_bytes()).map_err(|_| CipherError::Io {
        context: "passphrase must be valid utf-8".to_owned(),
    })?;
    Ok(SecretString::from(text.to_owned()))
}

fn parse_identities(
    secret: &SecretBytes,
) -> Result<Vec<Box<dyn Identity + Send + Sync>>, CipherError> {
    if secret.is_empty() {
        return Err(CipherError::AuthenticationFailed);
    }
    let file = IdentityFile::from_buffer(Cursor::new(secret.as_bytes()))
        .map_err(|_| CipherError::AuthenticationFailed)?;
    let identities = file
        .into_identities()
        .map_err(|_| CipherError::AuthenticationFailed)?;
    if identities.is_empty() {
        return Err(CipherError::AuthenticationFailed);
    }
    Ok(identities)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pq_keypair_should_have_age1pq_and_pq_secret_prefixes() {
        let (secret, recipient) = generate_pq_keypair();
        assert!(recipient.starts_with("age1pq1"));
        assert!(
            std::str::from_utf8(secret.as_bytes())
                .unwrap()
                .starts_with("AGE-SECRET-KEY-PQ-1")
        );
    }

    #[test]
    fn invalid_recipient_should_not_echo_input() {
        let cipher = AgeCipher::new();
        let mut out = Vec::new();
        let bad = "age1notarealkeysecretvalue";
        let err = cipher
            .encrypt_writer(&mut out, &EncryptionSpec::Recipient(bad.to_owned()))
            .err()
            .unwrap();
        assert_eq!(err, CipherError::InvalidRecipient);
        assert!(!err.to_string().contains(bad));
    }

    #[test]
    fn invalid_work_factor_should_fail_without_panicking() {
        let cipher = AgeCipher::new().with_scrypt_work_factor(0);
        let mut out = Vec::new();
        let err = cipher
            .encrypt_writer(
                &mut out,
                &EncryptionSpec::Passphrase(SecretBytes::new(b"test-pass".to_vec())),
            )
            .err()
            .unwrap();
        assert!(matches!(err, CipherError::Io { .. }));
    }

    struct FailWhenArmed {
        buf: Vec<u8>,
        armed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl Write for FailWhenArmed {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.armed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "sink broken"));
            }
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.armed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "flush broken"));
            }
            Ok(())
        }
    }

    #[test]
    fn encrypt_writer_checked_finish_should_surface_finalization_sink_error() {
        let (_, recipient) = generate_pq_keypair();
        let cipher = AgeCipher::armored();
        let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut sink = FailWhenArmed {
            buf: Vec::new(),
            armed: std::sync::Arc::clone(&armed),
        };
        let mut writer = cipher
            .encrypt_writer_checked(&mut sink, &EncryptionSpec::Recipient(recipient))
            .unwrap();
        writer.write_all(b"hello").unwrap();
        writer.flush().unwrap();
        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let err = writer.finish().unwrap_err();
        assert_eq!(
            err,
            CipherError::Io {
                context: "failed finalizing age encrypted stream".to_owned(),
            }
        );
    }
}
