//! Real cross-implementation post-quantum (`mlkem768x25519`) interoperability
//! tests between Rust `age 0.13.0` (`bak-cas::AgeCipher`) and Go `filippo.io/age`
//! (`>= v1.4.0`).
//!
//! Run explicitly with:
//! `BAK_INTEROP_AGE_DIR=/path/to/age/bin cargo test -p bak-cas --test pq_interop --locked -- --ignored --nocapture`

use std::env;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bak_cas::AgeCipher;
use bak_core::{BundleCipher, CipherError, DecryptionSpec, EncryptionSpec, SecretBytes};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestTempDir {
    path: PathBuf,
}

impl TestTempDir {
    fn new(prefix: &str) -> Result<Self, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| format!("system clock before unix epoch: {err}"))?
            .as_nanos();
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("{prefix}-{}-{nanos}-{seq}", std::process::id()));
        fs::create_dir_all(&dir)
            .map_err(|err| format!("failed to create temp dir {}: {err}", dir.display()))?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn age_tool_path(dir: &Path, name: &str) -> PathBuf {
    if cfg!(windows) {
        dir.join(format!("{name}.exe"))
    } else {
        dir.join(name)
    }
}

fn run_cmd(bin: &Path, args: &[&str], context: &str) -> Result<(), String> {
    let output = Command::new(bin)
        .args(args)
        .output()
        .map_err(|err| format!("failed to execute {context} ({}): {err}", bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "{context} failed with status {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(())
}

fn generate_go_pq_identity(
    age_keygen_bin: &Path,
    identity_path: &Path,
) -> Result<(SecretBytes, String), String> {
    let identity_str = identity_path
        .to_str()
        .ok_or_else(|| "identity path is not valid utf-8".to_owned())?;
    run_cmd(
        age_keygen_bin,
        &["-pq", "-o", identity_str],
        "age-keygen -pq",
    )?;

    let raw_identity = fs::read_to_string(identity_path)
        .map_err(|err| format!("failed to read generated identity file: {err}"))?;
    let recipient = raw_identity
        .lines()
        .find_map(|line| line.strip_prefix("# public key: "))
        .map(str::trim)
        .ok_or_else(|| "generated identity file missing public key header".to_owned())?
        .to_owned();
    if !recipient.starts_with("age1pq1") {
        return Err(format!(
            "expected hybrid PQ recipient prefix age1pq1, got length {}",
            recipient.len()
        ));
    }
    if !raw_identity.contains("AGE-SECRET-KEY-PQ-1") {
        return Err("generated identity missing AGE-SECRET-KEY-PQ-1 secret line".to_owned());
    }
    Ok((SecretBytes::new(raw_identity.into_bytes()), recipient))
}

fn decrypt_with_bak_cas(
    cipher: AgeCipher,
    ciphertext: &[u8],
    identity: &SecretBytes,
) -> Result<Vec<u8>, CipherError> {
    let mut cursor = Cursor::new(ciphertext);
    let mut reader = cipher.decrypt_reader(
        &mut cursor,
        &DecryptionSpec::Identity(SecretBytes::new(identity.as_bytes().to_vec())),
    )?;
    let mut out = Vec::new();
    reader
        .read_to_end(&mut out)
        .map_err(|_| CipherError::AuthenticationFailed)?;
    Ok(out)
}

fn flip_armored_body_char(armored: &[u8]) -> Result<Vec<u8>, String> {
    let mut text = String::from_utf8(armored.to_vec())
        .map_err(|err| format!("armored ciphertext is not utf-8: {err}"))?;
    let body_start = text
        .find('\n')
        .ok_or_else(|| "armored ciphertext missing header newline".to_owned())?
        + 1;
    let body_end = text
        .rfind("-----END AGE ENCRYPTED FILE-----")
        .ok_or_else(|| "armored ciphertext missing END marker".to_owned())?;
    let body = &text[body_start..body_end];
    let target_rel = body
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_ascii_alphanumeric())
        .map(|(idx, _)| idx)
        .ok_or_else(|| "armored ciphertext body has no alphanumeric characters".to_owned())?;
    let target_idx = body_start + target_rel;
    let original = text.as_bytes()[target_idx];
    let replacement = if original == b'A' { b'B' } else { b'A' };
    text.replace_range(
        target_idx..=target_idx,
        std::str::from_utf8(&[replacement]).map_err(|err| err.to_string())?,
    );
    Ok(text.into_bytes())
}

fn path_str<'a>(path: &'a Path, label: &str) -> Result<&'a str, String> {
    path.to_str()
        .ok_or_else(|| format!("{label} path is not valid utf-8"))
}

fn encrypt_armored_with_bak_cas(recipient: &str, payload: &[u8]) -> Result<Vec<u8>, String> {
    let mut armored = Vec::new();
    let mut writer = AgeCipher::armored()
        .encrypt_writer_checked(
            &mut armored,
            &EncryptionSpec::Recipient(recipient.to_owned()),
        )
        .map_err(|err| format!("bak-cas armored encrypt init failed: {err}"))?;
    writer
        .write_all(payload)
        .map_err(|err| format!("bak-cas armored encrypt write failed: {err}"))?;
    writer
        .finish()
        .map_err(|err| format!("bak-cas armored encrypt finish failed: {err}"))?;
    Ok(armored)
}

fn assert_rust_armored_to_go_roundtrip(
    dir: &Path,
    age_bin: &Path,
    primary_id_path: &Path,
    primary_recipient: &str,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    let rust_armored = encrypt_armored_with_bak_cas(primary_recipient, payload)?;
    let rust_armored_text = std::str::from_utf8(&rust_armored)
        .map_err(|err| format!("bak-cas armored output is not utf-8: {err}"))?;
    assert!(rust_armored_text.starts_with("-----BEGIN AGE ENCRYPTED FILE-----"));
    assert!(
        rust_armored_text
            .trim_end()
            .ends_with("-----END AGE ENCRYPTED FILE-----")
    );

    let rust_ct_path = dir.join("from_rust.age");
    let go_dec_path = dir.join("decrypted_by_go.bin");
    fs::write(&rust_ct_path, &rust_armored)
        .map_err(|err| format!("failed to write rust armored ciphertext: {err}"))?;
    run_cmd(
        age_bin,
        &[
            "-d",
            "-i",
            path_str(primary_id_path, "primary identity")?,
            "-o",
            path_str(&go_dec_path, "go decrypted output")?,
            path_str(&rust_ct_path, "rust ciphertext")?,
        ],
        "age -d -i (rust armored -> go)",
    )?;
    let go_decrypted = fs::read(&go_dec_path)
        .map_err(|err| format!("failed to read Go decrypted output: {err}"))?;
    assert_eq!(go_decrypted, payload);
    Ok(rust_armored)
}

fn assert_go_to_rust_and_rejections(
    dir: &Path,
    age_bin: &Path,
    primary_secret: &SecretBytes,
    wrong_secret: &SecretBytes,
    primary_recipient: &str,
    payload: &[u8],
    rust_armored: &[u8],
) -> Result<(), String> {
    let plain_path = dir.join("payload.bin");
    fs::write(&plain_path, payload)
        .map_err(|err| format!("failed to write plaintext fixture: {err}"))?;
    let plain_str = path_str(&plain_path, "plaintext fixture")?;

    // (b) Go age -r <age1pq1...> (binary AND -a armored) -> bak-cas decrypt.
    let go_bin_ct_path = dir.join("from_go.bin.age");
    run_cmd(
        age_bin,
        &[
            "-r",
            primary_recipient,
            "-o",
            path_str(&go_bin_ct_path, "go binary ciphertext")?,
            plain_str,
        ],
        "age -r (binary)",
    )?;
    let go_bin_ct = fs::read(&go_bin_ct_path)
        .map_err(|err| format!("failed to read go binary ciphertext: {err}"))?;
    let rust_dec_bin = decrypt_with_bak_cas(AgeCipher::new(), &go_bin_ct, primary_secret)
        .map_err(|err| format!("bak-cas failed decrypting Go binary PQ ciphertext: {err}"))?;
    assert_eq!(rust_dec_bin, payload);

    let go_arm_ct_path = dir.join("from_go.asc.age");
    run_cmd(
        age_bin,
        &[
            "-a",
            "-r",
            primary_recipient,
            "-o",
            path_str(&go_arm_ct_path, "go armored ciphertext")?,
            plain_str,
        ],
        "age -a -r (armored)",
    )?;
    let go_arm_ct = fs::read(&go_arm_ct_path)
        .map_err(|err| format!("failed to read go armored ciphertext: {err}"))?;
    let rust_dec_arm = decrypt_with_bak_cas(AgeCipher::armored(), &go_arm_ct, primary_secret)
        .map_err(|err| format!("bak-cas failed decrypting Go armored PQ ciphertext: {err}"))?;
    assert_eq!(rust_dec_arm, payload);

    // (c) Wrong age1pq1... identity rejected by bak-cas for both binary and armored ciphertexts.
    assert_eq!(
        decrypt_with_bak_cas(AgeCipher::new(), &go_bin_ct, wrong_secret),
        Err(CipherError::AuthenticationFailed)
    );
    assert_eq!(
        decrypt_with_bak_cas(AgeCipher::armored(), &go_arm_ct, wrong_secret),
        Err(CipherError::AuthenticationFailed)
    );

    // (d) Tampered armored ciphertext rejected by bak-cas (both Go- and Rust-produced).
    let tampered_go = flip_armored_body_char(&go_arm_ct)?;
    assert_eq!(
        decrypt_with_bak_cas(AgeCipher::armored(), &tampered_go, primary_secret),
        Err(CipherError::AuthenticationFailed)
    );
    let tampered_rust = flip_armored_body_char(rust_armored)?;
    assert_eq!(
        decrypt_with_bak_cas(AgeCipher::armored(), &tampered_rust, primary_secret),
        Err(CipherError::AuthenticationFailed)
    );
    Ok(())
}

#[test]
#[ignore = "requires Go age >= v1.4.0 binaries via BAK_INTEROP_AGE_DIR"]
fn pq_age_0_13_and_go_age_1_4_roundtrip() -> Result<(), String> {
    let age_dir_raw = env::var_os("BAK_INTEROP_AGE_DIR").ok_or_else(|| {
        "BAK_INTEROP_AGE_DIR must point to a directory containing age and age-keygen".to_owned()
    })?;
    let age_dir = PathBuf::from(age_dir_raw);
    let age_bin = age_tool_path(&age_dir, "age");
    let age_keygen_bin = age_tool_path(&age_dir, "age-keygen");
    if !age_bin.is_file() || !age_keygen_bin.is_file() {
        return Err(format!(
            "expected age and age-keygen binaries inside {}",
            age_dir.display()
        ));
    }

    let tmp = TestTempDir::new("bak-cas-pq-interop")?;
    let primary_id_path = tmp.path().join("primary.key");
    let wrong_id_path = tmp.path().join("wrong.key");
    let (primary_secret, primary_recipient) =
        generate_go_pq_identity(&age_keygen_bin, &primary_id_path)?;
    let (wrong_secret, _wrong_recipient) =
        generate_go_pq_identity(&age_keygen_bin, &wrong_id_path)?;

    // Multi-chunk binary payload (>128 KiB) with NUL, high bytes, and CRLF.
    let mut payload: Vec<u8> = b"bak-pq-interop-header\r\n\0\xff".to_vec();
    payload.extend((0..140_000usize).map(|idx| u8::try_from(idx % 251).unwrap_or(0)));

    // (a) Go age-keygen -pq -> bak-cas AgeCipher (armored) -> Go age -d -i -> byte-exact.
    let rust_armored = assert_rust_armored_to_go_roundtrip(
        tmp.path(),
        &age_bin,
        &primary_id_path,
        &primary_recipient,
        &payload,
    )?;

    // (b)-(d) Go -> Rust binary/armored, wrong identity rejection, tampered armor rejection.
    assert_go_to_rust_and_rejections(
        tmp.path(),
        &age_bin,
        &primary_secret,
        &wrong_secret,
        &primary_recipient,
        &payload,
        &rust_armored,
    )
}
