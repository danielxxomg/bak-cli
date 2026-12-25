//! Integration tests for `LightweightScanner`, `AgeCipher`, and framed bundle
//! import/export security invariants.

#![expect(clippy::unwrap_used, reason = "integration tests assert explicitly")]

#[expect(
    dead_code,
    reason = "shared MockFs helpers are exercised across integration test binaries"
)]
mod common;

use std::io::{Read, Write};

use bak_cas::{
    AgeCipher, BUNDLE_FORMAT_VERSION, BUNDLE_MAGIC, CasError, DEFAULT_MAX_BUNDLE_BYTES,
    FlatCasStore, LightweightScanner, MAX_BUNDLE_HEADER_BYTES, export_encrypted_bundle,
    export_plain_dir, generate_pq_keypair, import_encrypted_bundle, import_encrypted_bundle_bytes,
    sha256_bytes,
};
use bak_core::{
    BundleCipher, CanonicalRelPath, CipherError, CleanScanProof, CoreError, CredentialExportAck,
    DecryptionSpec, EncryptionSpec, EntryKind, EntryMeta, ExportEntry, ExportError, ExportPlan,
    ImportError, ImportLimits, SafeFs, SecretBytes, SensitivityClass, SnapshotId, VerifiedRoot,
};
use common::MockFs;
use serde_json::json;

fn root(raw: &str) -> VerifiedRoot {
    VerifiedRoot::from_checked_string(raw.to_owned()).unwrap()
}

fn rel(raw: &str) -> CanonicalRelPath {
    CanonicalRelPath::parse(raw).unwrap()
}

fn snap_id() -> SnapshotId {
    SnapshotId::parse("snap_20261225T053800Z_deadbeef").unwrap()
}

fn seed_export_entry(
    store: &FlatCasStore,
    fs: &MockFs,
    path: &str,
    data: &[u8],
    sensitivity: SensitivityClass,
) -> ExportEntry {
    let put = store.put_blob(fs, data).unwrap();
    ExportEntry {
        path: rel(path),
        meta: EntryMeta {
            size: data.len() as u64,
            mode: 0o600,
            mtime_unix: 1_700_000_123,
            kind: EntryKind::Regular,
            digest: Some(put.digest),
        },
        sensitivity,
    }
}

fn encrypt_raw_frame(cipher: AgeCipher, spec: &EncryptionSpec, frame: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = cipher.encrypt_writer(&mut out, spec).unwrap();
        enc.write_all(frame).unwrap();
        enc.flush().unwrap();
    }
    out
}

fn make_frame(header_json: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::new();
    frame.extend_from_slice(BUNDLE_MAGIC);
    let len = u32::try_from(header_json.len()).unwrap();
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(header_json);
    frame.extend_from_slice(payload);
    frame
}

#[test]
fn scanner_should_detect_all_provider_prefixes_without_leaking_values() {
    let scanner = LightweightScanner::new();
    let path = rel(".claude/settings.json");
    let samples = [
        ("ghp_1234567890abcdef1234", "provider-token-github-pat"),
        ("gho_1234567890abcdef1234", "provider-token-github-oauth"),
        ("ghu_1234567890abcdef1234", "provider-token-github-user"),
        ("ghs_1234567890abcdef1234", "provider-token-github-app"),
        ("ghr_1234567890abcdef1234", "provider-token-github-refresh"),
        (
            "github_pat_11AA22BB33CC44DD",
            "provider-token-github-fine-grained",
        ),
        ("sk-ant-api03-abcdef123456", "provider-token-anthropic"),
        ("sk-proj-abcdef1234567890", "provider-token-openai-project"),
        ("sk-abcdef1234567890", "provider-token-openai"),
        ("AIzaSyA1B2C3D4E5F6G7H8", "provider-token-google-api"),
        ("AKIAIOSFODNN7EXAMPLE", "provider-key-aws-access"),
        ("ASIAIOSFODNN7EXAMPLE", "provider-key-aws-session"),
        ("xoxb-123456789-abcdef", "provider-token-slack-bot"),
        ("xoxp-123456789-abcdef", "provider-token-slack-user"),
        ("xoxa-123456789-abcdef", "provider-token-slack-app"),
        ("xapp-123456789-abcdef", "provider-token-slack-app-level"),
        ("glpat-AbCdEf1234567890", "provider-token-gitlab-pat"),
        ("gldt-AbCdEf1234567890", "provider-token-gitlab-deploy"),
        ("AGE-SECRET-KEY-PQ-1SECRETVALUE", "age-secret-key"),
        ("-----BEGIN OPENSSH PRIVATE KEY-----", "pem-header"),
        ("npm_1234567890abcdef", "provider-token-npm"),
        ("hf_1234567890abcdef", "provider-token-huggingface"),
    ];

    for (secret, expected_rule) in samples {
        let body = format!("{{\"token\": \"{secret}\"}}");
        let findings = scanner.scan_entries(&[(&path, Some(body.as_bytes()))]);
        assert_eq!(findings.len(), 1, "expected hit for rule {expected_rule}");
        assert_eq!(findings[0].rule.as_ref(), expected_rule);
        assert!(matches!(
            findings[0].sensitivity,
            SensitivityClass::DetectedSecret { .. }
        ));
        assert!(
            !format!("{:?}", findings[0]).contains(secret),
            "Debug leaked secret for {expected_rule}"
        );
        assert!(
            !format!("{}", findings[0]).contains(secret),
            "Display leaked secret for {expected_rule}"
        );
    }
}

#[test]
fn scanner_should_detect_high_entropy_assignments_and_ignore_placeholders() {
    let scanner = LightweightScanner::new();
    let path = rel(".codex/config.toml");

    let secret_val = "r9K2mP7xQ4vL8nT1zW6yB3";
    let positives = [
        format!("api_key = \"{secret_val}\""),
        format!("access-token: {secret_val}"),
        format!("{{\"authToken\": \"{secret_val}\"}}"),
        format!("client_secret=\"{secret_val}\""),
        format!("password = '{secret_val}'"),
        format!("secret: {secret_val}"),
        format!("Authorization: Bearer {secret_val}"),
    ];
    for sample in positives {
        let findings = scanner.scan_entries(&[(&path, Some(sample.as_bytes()))]);
        assert_eq!(findings.len(), 1, "expected hit for: {sample}");
        assert!(!format!("{:?}", findings[0]).contains(secret_val));
        assert!(!format!("{}", findings[0]).contains(secret_val));
    }

    let benign = br#"
model = "claude-sonnet-4"
theme = "dark"
api_key = "YOUR_API_KEY_1234567890"
access_token = "EXAMPLE_TOKEN_1234567890"
auth_token = "xxxxxxxxxxxxxxxxxxxxxxxx"
client_secret = "000000000000000000000000"
password = "<enter-password-here-now>"
secret = "${MY_APP_SECRET_VARIABLE}"
note = "task-runner and disk-cache settings"
short_key = "abc123"
"#;
    assert_eq!(scanner.scan_entries(&[(&path, Some(benign))]), []);
}

#[test]
fn scanner_should_short_circuit_layer1_policy_rules() {
    let scanner = LightweightScanner::with_extra_auth_rules(vec!["custom-secret.ini".to_owned()]);
    assert!(matches!(
        scanner.scan_entry(&rel(".ssh/id_ed25519"), Some(b"ghp_1234567890abcdef")),
        SensitivityClass::AlwaysExcluded { .. }
    ));
    assert!(matches!(
        scanner.scan_entry(&rel(".claude/.credentials.json"), None),
        SensitivityClass::CredentialFile { .. }
    ));
    assert!(matches!(
        scanner.scan_entry(&rel(".cursor/custom-secret.ini"), None),
        SensitivityClass::CredentialFile { .. }
    ));
}

#[test]
fn age_cipher_should_roundtrip_pq_binary_and_armored_and_multichunk() {
    let (sk, pk) = generate_pq_keypair();
    let other = generate_pq_keypair();
    let payload: Vec<u8> = (0..150_000usize)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();

    for armored in [false, true] {
        let cipher = AgeCipher::new().with_armor(armored);
        let mut ciphertext = Vec::new();
        {
            let mut writer = cipher
                .encrypt_writer(&mut ciphertext, &EncryptionSpec::Recipient(pk.clone()))
                .unwrap();
            writer.write_all(&payload).unwrap();
            writer.flush().unwrap();
        }
        if armored {
            let text = std::str::from_utf8(&ciphertext).unwrap();
            assert!(text.starts_with("-----BEGIN AGE ENCRYPTED FILE-----"));
            assert!(
                text.trim_end()
                    .ends_with("-----END AGE ENCRYPTED FILE-----")
            );
        }

        let mut cursor = std::io::Cursor::new(&ciphertext);
        let mut reader = cipher
            .decrypt_reader(
                &mut cursor,
                &DecryptionSpec::Identity(SecretBytes::new(sk.as_bytes().to_vec())),
            )
            .unwrap();
        let mut roundtripped = Vec::new();
        reader.read_to_end(&mut roundtripped).unwrap();
        assert_eq!(roundtripped, payload);

        let mut wrong_cursor = std::io::Cursor::new(&ciphertext);
        let wrong_err = cipher
            .decrypt_reader(
                &mut wrong_cursor,
                &DecryptionSpec::Identity(SecretBytes::new(other.0.as_bytes().to_vec())),
            )
            .err()
            .unwrap();
        assert_eq!(wrong_err, CipherError::AuthenticationFailed);

        // Flipping a byte near the end must fail authenticated decryption.
        let mut tampered = ciphertext.clone();
        let last = tampered.len() - if armored { 40 } else { 1 };
        tampered[last] ^= 0x01;
        let mut tampered_cursor = std::io::Cursor::new(&tampered);
        let tampered_res = cipher
            .decrypt_reader(
                &mut tampered_cursor,
                &DecryptionSpec::Identity(SecretBytes::new(sk.as_bytes().to_vec())),
            )
            .and_then(|mut r| {
                let mut buf = Vec::new();
                r.read_to_end(&mut buf)
                    .map_err(|_| CipherError::AuthenticationFailed)
            });
        assert!(tampered_res.is_err());
    }
}

#[test]
fn age_cipher_should_roundtrip_passphrase_and_reject_classic_x25519_encryption() {
    let cipher = AgeCipher::new().with_scrypt_work_factor(4);
    let pass = b"correct-horse-battery-staple";
    let plaintext = b"agent config backup payload";

    let mut ciphertext = Vec::new();
    {
        let mut writer = cipher
            .encrypt_writer(
                &mut ciphertext,
                &EncryptionSpec::Passphrase(SecretBytes::new(pass.to_vec())),
            )
            .unwrap();
        writer.write_all(plaintext).unwrap();
        writer.flush().unwrap();
    }

    let mut cursor = std::io::Cursor::new(&ciphertext);
    let mut reader = cipher
        .decrypt_reader(
            &mut cursor,
            &DecryptionSpec::Passphrase(SecretBytes::new(pass.to_vec())),
        )
        .unwrap();
    let mut out = Vec::new();
    reader.read_to_end(&mut out).unwrap();
    assert_eq!(out, plaintext);

    let mut wrong_cursor = std::io::Cursor::new(&ciphertext);
    assert_eq!(
        cipher
            .decrypt_reader(
                &mut wrong_cursor,
                &DecryptionSpec::Passphrase(SecretBytes::new(b"wrong-passphrase".to_vec())),
            )
            .err()
            .unwrap(),
        CipherError::AuthenticationFailed
    );

    // Classic X25519 encryption is intentionally disabled without the `legacy` feature.
    let mut sink = Vec::new();
    let classic = "age1t7rxyev2z3rw82stdlrrepyc39nvn86l5078zqkf5uasdy86jp6svpy7pa";
    assert_eq!(
        cipher
            .encrypt_writer(&mut sink, &EncryptionSpec::Recipient(classic.to_owned()))
            .err()
            .unwrap(),
        CipherError::InvalidRecipient
    );
}

#[test]
fn double_lock_encrypted_export_and_import_should_keep_only_ciphertext_on_disk() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(root("/store"));
    let out_root = root("/out");
    let (sk, pk) = generate_pq_keypair();
    let cipher = AgeCipher::new();
    let secret_bytes = br#"{"oauthToken":"ghp_1234567890abcdef1234"}"#;
    let entries = sample_double_lock_entries(&store, &fs, secret_bytes);

    assert_eq!(
        CredentialExportAck::from_explicit_flags(true, false).unwrap_err(),
        ExportError::CredentialsNotConfirmed
    );
    let ack = CredentialExportAck::from_explicit_flags(true, true).unwrap();
    let plan = ExportPlan::new_excluding_credentials(snap_id(), vec![])
        .include_credentials(ack, entries)
        .seal_with(EncryptionSpec::Recipient(pk));

    fs.reset_counters();
    let bundle_rel = rel("exports/backup.bak.age");
    let meta = export_encrypted_bundle(
        &store,
        &fs,
        &out_root,
        &bundle_rel,
        plan,
        &cipher,
        1_700_000_200,
        DEFAULT_MAX_BUNDLE_BYTES,
    )
    .unwrap();

    // Only one atomic write (the ciphertext file) with mode 0600 ever occurs.
    let (write_calls, _, _, _) = fs.mutation_counts();
    assert_eq!(write_calls, 1);
    assert_eq!(
        fs.raw_mode(&out_root, "exports/backup.bak.age"),
        Some(0o600)
    );
    assert!(meta.contains_credentials);
    assert!(meta.contains_rotating_auth);
    assert_eq!(meta.entry_count, 3);
    assert_eq!(meta.skipped_credentials.len(), 1);

    let on_disk = fs.raw_read(&out_root, "exports/backup.bak.age").unwrap();
    assert!(
        !on_disk
            .windows(b"ghp_1234567890abcdef1234".len())
            .any(|w| w == b"ghp_1234567890abcdef1234")
    );

    let dec = DecryptionSpec::Identity(SecretBytes::new(sk.as_bytes().to_vec()));
    let denied = import_encrypted_bundle(
        &fs,
        &out_root,
        &bundle_rel,
        &cipher,
        &dec,
        &ImportLimits::default(),
        false,
    )
    .unwrap_err();
    assert_eq!(
        denied,
        CasError::Core(CoreError::Import(ImportError::CredentialsRequireOptIn))
    );

    let imported = import_encrypted_bundle(
        &fs,
        &out_root,
        &bundle_rel,
        &cipher,
        &dec,
        &ImportLimits::default(),
        true,
    )
    .unwrap();
    assert!(imported.contains_credentials);
    assert!(imported.contains_rotating_auth);
    assert_eq!(imported.entries.len(), 3);
    assert_eq!(imported.restore_plan.targets().len(), 3);

    let cred_entry = imported
        .entries
        .iter()
        .find(|e| e.entry.path.as_str() == ".claude/.credentials.json")
        .unwrap();
    assert_eq!(
        cred_entry.payload.as_deref().map(Vec::as_slice),
        Some(secret_bytes.as_slice())
    );
    assert!(!format!("{cred_entry:?}").contains("ghp_1234567890abcdef1234"));
}

fn sample_double_lock_entries(
    store: &FlatCasStore,
    fs: &MockFs,
    secret_bytes: &[u8],
) -> Vec<ExportEntry> {
    vec![
        seed_export_entry(
            store,
            fs,
            ".claude/settings.json",
            br#"{"theme":"nord"}"#,
            SensitivityClass::Clean,
        ),
        seed_export_entry(
            store,
            fs,
            ".claude/.credentials.json",
            secret_bytes,
            SensitivityClass::CredentialFile {
                rule: std::borrow::Cow::Borrowed("claude-credentials-json"),
            },
        ),
        ExportEntry {
            path: rel(".claude/skills/link"),
            meta: EntryMeta {
                size: "../shared".len() as u64,
                mode: 0o777,
                mtime_unix: 1_700_000_124,
                kind: EntryKind::Symlink {
                    target: "../shared".to_owned(),
                },
                digest: None,
            },
            sensitivity: SensitivityClass::Clean,
        },
        seed_export_entry(
            store,
            fs,
            ".ssh/id_ed25519",
            b"PRIVATE KEY MATERIAL",
            SensitivityClass::AlwaysExcluded {
                rule: std::borrow::Cow::Borrowed("ssh-private-key"),
            },
        ),
    ]
}

#[test]
fn plain_dir_export_should_require_clean_scan_and_reject_escaping_symlinks() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(root("/store"));
    let out_root = root("/plain");
    let scanner = LightweightScanner::new();

    let dirty_bytes = b"token = sk-ant-api03-secretvalue123";
    let clean_bytes = br#"{"ok":true}"#;
    let dirty_path = rel(".claude/notes.txt");
    let findings = scanner.scan_entries(&[(&dirty_path, Some(dirty_bytes))]);
    assert_eq!(
        CleanScanProof::from_zero_hits(findings.len()).unwrap_err(),
        ExportError::SecretsDetected { hit_count: 1 }
    );

    let clean_entries = vec![
        seed_export_entry(
            &store,
            &fs,
            ".claude/settings.json",
            clean_bytes,
            SensitivityClass::Clean,
        ),
        seed_export_entry(
            &store,
            &fs,
            ".claude/.credentials.json",
            b"{}",
            SensitivityClass::CredentialFile {
                rule: std::borrow::Cow::Borrowed("claude-credentials-json"),
            },
        ),
        ExportEntry {
            path: rel(".claude/skills/link"),
            meta: EntryMeta {
                size: "../shared".len() as u64,
                mode: 0o777,
                mtime_unix: 10,
                kind: EntryKind::Symlink {
                    target: "../shared".to_owned(),
                },
                digest: None,
            },
            sensitivity: SensitivityClass::Clean,
        },
    ];
    let plan = ExportPlan::new_excluding_credentials(snap_id(), clean_entries);
    let proof = CleanScanProof::from_zero_hits(0).unwrap();
    let count = export_plain_dir(&store, &fs, &out_root, plan, proof).unwrap();
    assert_eq!(count, 2);
    assert_eq!(fs.raw_mode(&out_root, ".claude/settings.json"), Some(0o600));
    assert!(!fs.exists(&out_root, ".claude/.credentials.json"));
    assert_eq!(
        fs.read_link(&out_root, &rel(".claude/skills/link"))
            .unwrap(),
        "../shared"
    );

    // Escaping symlink must fail before writing any output file.
    let bad_root = root("/plain-bad");
    let bad_plan = ExportPlan::new_excluding_credentials(
        snap_id(),
        vec![
            seed_export_entry(
                &store,
                &fs,
                ".claude/settings.json",
                clean_bytes,
                SensitivityClass::Clean,
            ),
            ExportEntry {
                path: rel(".claude/bad-link"),
                meta: EntryMeta {
                    size: "/etc/passwd".len() as u64,
                    mode: 0o777,
                    mtime_unix: 10,
                    kind: EntryKind::Symlink {
                        target: "/etc/passwd".to_owned(),
                    },
                    digest: None,
                },
                sensitivity: SensitivityClass::Clean,
            },
        ],
    );
    let err = export_plain_dir(
        &store,
        &fs,
        &bad_root,
        bad_plan,
        CleanScanProof::from_zero_hits(0).unwrap(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        CasError::Core(CoreError::Import(ImportError::EscapingSymlink))
    );
    assert!(!fs.exists(&bad_root, ".claude/settings.json"));
}

fn small_limits() -> ImportLimits {
    ImportLimits {
        max_entries: 2,
        max_total_bytes: 128,
        max_file_bytes: 64,
    }
}

fn header_json(contains_credentials: bool, entries: &serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "format_version": BUNDLE_FORMAT_VERSION,
        "snapshot_id": snap_id().as_str(),
        "created_at_unix": 100,
        "contains_credentials": contains_credentials,
        "contains_rotating_auth": false,
        "skipped_credentials": [],
        "entries": entries
    }))
    .unwrap()
}

#[test]
fn import_should_reject_oversized_header_and_bad_version_and_size_bomb() {
    let (sk, pk) = generate_pq_keypair();
    let cipher = AgeCipher::new();
    let enc_spec = EncryptionSpec::Recipient(pk);
    let dec_spec = DecryptionSpec::Identity(SecretBytes::new(sk.as_bytes().to_vec()));
    let limits = small_limits();

    let mut bomb_header = Vec::from(*BUNDLE_MAGIC);
    bomb_header.extend_from_slice(
        &u32::try_from(MAX_BUNDLE_HEADER_BYTES + 1)
            .unwrap()
            .to_le_bytes(),
    );
    let ct = encrypt_raw_frame(cipher, &enc_spec, &bomb_header);
    assert_eq!(
        import_encrypted_bundle_bytes(&ct, &cipher, &dec_spec, &limits, false).unwrap_err(),
        CasError::BundleHeaderTooLarge {
            max_bytes: MAX_BUNDLE_HEADER_BYTES,
        }
    );

    let bad_ver = serde_json::to_vec(&json!({
        "format_version": 99,
        "snapshot_id": snap_id().as_str(),
        "created_at_unix": 100,
        "contains_credentials": false,
        "contains_rotating_auth": false,
        "skipped_credentials": [],
        "entries": []
    }))
    .unwrap();
    let ct = encrypt_raw_frame(cipher, &enc_spec, &make_frame(&bad_ver, b""));
    assert_eq!(
        import_encrypted_bundle_bytes(&ct, &cipher, &dec_spec, &limits, false).unwrap_err(),
        CasError::UnsupportedBundleVersion { version: 99 }
    );

    let digest = sha256_bytes(b"ok").to_hex();
    let huge = header_json(
        false,
        &json!([{
            "path": ".claude/big.json",
            "kind": "regular",
            "size": 65,
            "mode": 384,
            "mtime_unix": 100,
            "sha256": digest
        }]),
    );
    let ct = encrypt_raw_frame(cipher, &enc_spec, &make_frame(&huge, b""));
    assert_eq!(
        import_encrypted_bundle_bytes(&ct, &cipher, &dec_spec, &limits, false).unwrap_err(),
        CasError::Core(CoreError::Import(ImportError::FileSizeExceeded {
            actual: 65,
            limit: 64,
        }))
    );
}

#[test]
fn import_should_reject_traversal_escaping_symlink_forged_flags_tampering_and_trailing_bytes() {
    let (sk, pk) = generate_pq_keypair();
    let cipher = AgeCipher::new();
    let enc_spec = EncryptionSpec::Recipient(pk);
    let dec_spec = DecryptionSpec::Identity(SecretBytes::new(sk.as_bytes().to_vec()));
    let limits = small_limits();
    let digest = sha256_bytes(b"ok").to_hex();

    let traversal = header_json(
        false,
        &json!([{
            "path": "../evil", "kind": "regular", "size": 2, "mode": 384, "mtime_unix": 100, "sha256": digest
        }]),
    );
    let ct = encrypt_raw_frame(cipher, &enc_spec, &make_frame(&traversal, b"ok"));
    assert!(matches!(
        import_encrypted_bundle_bytes(&ct, &cipher, &dec_spec, &limits, false).unwrap_err(),
        CasError::Core(CoreError::Import(ImportError::InvalidPath(_)))
    ));

    let abs_link = header_json(
        false,
        &json!([{
            "path": ".claude/evil", "kind": "symlink", "size": "/etc/passwd".len(), "mode": 511, "mtime_unix": 100, "symlink_target": "/etc/passwd"
        }]),
    );
    let ct = encrypt_raw_frame(cipher, &enc_spec, &make_frame(&abs_link, b""));
    assert_eq!(
        import_encrypted_bundle_bytes(&ct, &cipher, &dec_spec, &limits, false).unwrap_err(),
        CasError::Core(CoreError::Import(ImportError::EscapingSymlink))
    );

    let forged = header_json(
        false,
        &json!([{
            "path": ".claude/.credentials.json", "kind": "regular", "size": 2, "mode": 384, "mtime_unix": 100, "sha256": digest
        }]),
    );
    let ct = encrypt_raw_frame(cipher, &enc_spec, &make_frame(&forged, b"ok"));
    assert_eq!(
        import_encrypted_bundle_bytes(&ct, &cipher, &dec_spec, &limits, false).unwrap_err(),
        CasError::Core(CoreError::Import(ImportError::CredentialsRequireOptIn))
    );

    let valid_hdr = header_json(
        false,
        &json!([{
            "path": ".claude/settings.json", "kind": "regular", "size": 2, "mode": 384, "mtime_unix": 100, "sha256": digest
        }]),
    );
    let ct = encrypt_raw_frame(cipher, &enc_spec, &make_frame(&valid_hdr, b"no"));
    assert!(matches!(
        import_encrypted_bundle_bytes(&ct, &cipher, &dec_spec, &limits, false).unwrap_err(),
        CasError::BundleIntegrityMismatch { .. }
    ));

    let ct = encrypt_raw_frame(cipher, &enc_spec, &make_frame(&valid_hdr, b"ok!"));
    assert!(matches!(
        import_encrypted_bundle_bytes(&ct, &cipher, &dec_spec, &limits, false).unwrap_err(),
        CasError::BundleFormat { .. }
    ));
}

#[test]
fn export_should_reject_bundle_exceeding_max_bundle_bytes() {
    let fs = MockFs::new();
    let store = FlatCasStore::new(root("/store"));
    let out_root = root("/out");
    let (_, pk) = generate_pq_keypair();
    let cipher = AgeCipher::new();
    let entry = seed_export_entry(
        &store,
        &fs,
        ".claude/settings.json",
        b"0123456789abcdef",
        SensitivityClass::Clean,
    );
    let plan = ExportPlan::new_excluding_credentials(snap_id(), vec![entry])
        .seal_with(EncryptionSpec::Recipient(pk));
    let err = export_encrypted_bundle(
        &store,
        &fs,
        &out_root,
        &rel("tiny.bak.age"),
        plan,
        &cipher,
        100,
        8,
    )
    .unwrap_err();
    assert_eq!(err, CasError::BundleTooLarge { max_bytes: 8 });
    assert!(!fs.exists(&out_root, "tiny.bak.age"));
}
