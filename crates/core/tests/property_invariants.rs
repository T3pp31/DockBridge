//! Deterministic property-based tests for security and configuration invariants.
//!
//! Uses a fixed-seed SplitMix64 generator so runs are 100% reproducible across
//! local runs and CI without adding external crate dependencies.

use std::path::Path;

use dockbridge_core::{
    clamp_transfer_chunk_size, ensure_remote_path_within_root, fingerprint_sha256,
    normalize_remote_path, u64_to_usize_or_invalid, validate_remote_entry_name,
    validate_transfer_chunk_size, AppConfig, ConfigError, SftpError, MAX_TRANSFER_CHUNK_SIZE_BYTES,
    MIN_TRANSFER_CHUNK_SIZE_BYTES,
};
use ssh_key::private::Ed25519Keypair;

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        (self.next_u64() as usize) % upper
    }

    fn gen_segment(&mut self, alphabet: &[u8], max_len: usize) -> String {
        let len = 1 + self.gen_range(max_len);
        let mut out = String::with_capacity(len);
        for _ in 0..len {
            let idx = self.gen_range(alphabet.len());
            out.push(alphabet[idx] as char);
        }
        out
    }
}

const SAFE_SEGMENT_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_-";

fn ed25519_public_key_from_seed(seed: &[u8; 32]) -> ssh_key::PublicKey {
    let private_key = ssh_key::PrivateKey::from(Ed25519Keypair::from_seed(seed));
    private_key.public_key().clone()
}

#[test]
fn property_normalize_remote_path_is_idempotent_and_canonical() {
    let mut rng = SplitMix64::new(0xD0C4_B101);
    for _ in 0..500 {
        let segment_count = rng.gen_range(6);
        let mut raw = String::new();
        if rng.gen_range(2) == 0 {
            raw.push('/');
        }
        for i in 0..segment_count {
            if i > 0 {
                let slash_count = 1 + rng.gen_range(4);
                for _ in 0..slash_count {
                    raw.push('/');
                }
            }
            raw.push_str(&rng.gen_segment(SAFE_SEGMENT_ALPHABET, 8));
        }
        let trailing_slashes = rng.gen_range(3);
        for _ in 0..trailing_slashes {
            raw.push('/');
        }

        let normalized = normalize_remote_path(&raw).expect("safe path should normalize");
        assert!(
            normalized.starts_with('/'),
            "must be absolute: {normalized}"
        );
        assert!(
            !normalized.contains("//"),
            "must collapse duplicate slashes: {normalized}"
        );
        assert!(
            normalized == "/" || !normalized.ends_with('/'),
            "must strip trailing slashes: {normalized}"
        );
        assert_eq!(
            normalize_remote_path(&normalized).expect("second normalization must succeed"),
            normalized,
            "normalize_remote_path must be idempotent"
        );
    }
}

#[test]
fn property_normalize_remote_path_always_rejects_traversal_and_null() {
    let mut rng = SplitMix64::new(0xD0C4_B102);
    for _ in 0..300 {
        let prefix = rng.gen_segment(SAFE_SEGMENT_ALPHABET, 6);
        let suffix = rng.gen_segment(SAFE_SEGMENT_ALPHABET, 6);

        let traversal = format!("/{prefix}/../{suffix}");
        assert!(
            matches!(
                normalize_remote_path(&traversal),
                Err(SftpError::InvalidRemotePath { .. })
            ),
            "traversal path must be rejected: {traversal}"
        );

        let with_null = format!("/{prefix}\0{suffix}");
        assert!(
            matches!(
                normalize_remote_path(&with_null),
                Err(SftpError::InvalidRemotePath { .. })
            ),
            "null byte path must be rejected"
        );
    }
}

#[test]
fn property_validate_remote_entry_name_invariants() {
    let mut rng = SplitMix64::new(0xD0C4_B103);
    for _ in 0..400 {
        let base = rng.gen_segment(SAFE_SEGMENT_ALPHABET, 10);
        assert!(
            validate_remote_entry_name(&base).is_ok(),
            "benign entry name should pass: {base}"
        );

        let embedded_dots = format!("{base}..{base}");
        assert!(
            validate_remote_entry_name(&embedded_dots).is_ok(),
            "non-traversal double dots inside name should pass: {embedded_dots}"
        );

        let with_slash = format!("{base}/child");
        assert!(matches!(
            validate_remote_entry_name(&with_slash),
            Err(SftpError::InvalidRemotePath { .. })
        ));

        let with_null = format!("{base}\0x");
        assert!(matches!(
            validate_remote_entry_name(&with_null),
            Err(SftpError::InvalidRemotePath { .. })
        ));
    }
}

#[test]
fn property_ensure_remote_path_within_root_blocks_sibling_prefix_escape() {
    let mut rng = SplitMix64::new(0xD0C4_B104);
    for _ in 0..400 {
        let seg1 = rng.gen_segment(SAFE_SEGMENT_ALPHABET, 6);
        let seg2 = rng.gen_segment(SAFE_SEGMENT_ALPHABET, 6);
        let child = rng.gen_segment(SAFE_SEGMENT_ALPHABET, 6);

        let root = format!("/{seg1}/{seg2}");
        let nested = format!("{root}/{child}");
        let sibling = format!("{root}{child}");

        assert!(ensure_remote_path_within_root(&root, &root).is_ok());
        assert!(ensure_remote_path_within_root(&root, &nested).is_ok());
        assert!(
            matches!(
                ensure_remote_path_within_root(&root, &sibling),
                Err(SftpError::InvalidRemotePath { .. })
            ),
            "sibling prefix must be rejected: root={root}, sibling={sibling}"
        );
    }
}

#[test]
fn property_transfer_chunk_size_clamp_and_validate_invariants() {
    let mut rng = SplitMix64::new(0xD0C4_B105);
    let edge_values = [
        0usize,
        1,
        MIN_TRANSFER_CHUNK_SIZE_BYTES - 1,
        MIN_TRANSFER_CHUNK_SIZE_BYTES,
        MAX_TRANSFER_CHUNK_SIZE_BYTES,
        MAX_TRANSFER_CHUNK_SIZE_BYTES + 1,
        usize::MAX / 2,
    ];

    for value in edge_values
        .into_iter()
        .chain((0..500).map(|_| (rng.next_u64() as usize) % (MAX_TRANSFER_CHUNK_SIZE_BYTES * 2)))
    {
        let clamped = clamp_transfer_chunk_size(value);
        assert!(
            (MIN_TRANSFER_CHUNK_SIZE_BYTES..=MAX_TRANSFER_CHUNK_SIZE_BYTES).contains(&clamped),
            "clamped chunk size out of bounds: {clamped}"
        );
        assert_eq!(
            clamp_transfer_chunk_size(clamped),
            clamped,
            "clamp_transfer_chunk_size must be idempotent"
        );

        match validate_transfer_chunk_size(value) {
            Ok(validated) => {
                assert!(value <= MAX_TRANSFER_CHUNK_SIZE_BYTES);
                assert_eq!(validated, clamped);
            }
            Err(ConfigError::InvalidTransferChunkSize { value: v, min, max }) => {
                assert!(value > MAX_TRANSFER_CHUNK_SIZE_BYTES);
                assert_eq!(v, value);
                assert_eq!(min, MIN_TRANSFER_CHUNK_SIZE_BYTES);
                assert_eq!(max, MAX_TRANSFER_CHUNK_SIZE_BYTES);
            }
            Err(other) => panic!("unexpected error variant: {other:?}"),
        }
    }
}

#[test]
fn property_app_config_validate_enforces_numeric_bounds() {
    let mut rng = SplitMix64::new(0xD0C4_B106);
    let safe_kh = Path::new("target/prop-known-hosts.json").to_path_buf();
    let safe_openssh = Path::new("target/prop-openssh-known-hosts").to_path_buf();

    for _ in 0..300 {
        let timeout = 1 + (rng.next_u64() % 3600);
        let health = 1 + (rng.next_u64() % 3600);
        let retries = (rng.next_u64() % 11) as u32;
        let depth = 1 + (rng.next_u64() % 1024) as u32;
        let chunk = (rng.next_u64() as usize) % (MAX_TRANSFER_CHUNK_SIZE_BYTES + 1);

        let config = AppConfig {
            connection_timeout_secs: timeout,
            session_health_check_interval_secs: health,
            transfer_retry_count: retries,
            transfer_chunk_size_bytes: chunk,
            directory_walk_max_depth: depth,
            known_hosts_path: safe_kh.clone(),
            openssh_known_hosts_path: safe_openssh.clone(),
            ..AppConfig::default()
        };

        let validated = config.validate().expect("in-range config must validate");
        assert!(
            (MIN_TRANSFER_CHUNK_SIZE_BYTES..=MAX_TRANSFER_CHUNK_SIZE_BYTES)
                .contains(&validated.transfer_chunk_size_bytes)
        );
        assert!((1..=256).contains(&validated.transfer_download_pipeline_depth));
        assert!((1..=256).contains(&validated.transfer_upload_pipeline_depth));
    }

    assert!(u64_to_usize_or_invalid("chunk", 1024).is_ok());
}

#[test]
fn property_fingerprint_sha256_format_and_determinism() {
    let mut rng = SplitMix64::new(0xD0C4_B107);
    for _ in 0..200 {
        let mut seed = [0u8; 32];
        for chunk in seed.chunks_mut(8) {
            chunk.copy_from_slice(&rng.next_u64().to_le_bytes());
        }
        let key = ed25519_public_key_from_seed(&seed);
        let fp1 = fingerprint_sha256(&key);
        let fp2 = fingerprint_sha256(&key);
        assert_eq!(fp1, fp2, "fingerprint_sha256 must be deterministic");
        assert!(
            fp1.starts_with("SHA256:"),
            "fingerprint must use OpenSSH SHA256 prefix: {fp1}"
        );

        let mut mutated_seed = seed;
        mutated_seed[0] ^= 0x01;
        let mutated_key = ed25519_public_key_from_seed(&mutated_seed);
        assert_ne!(
            fp1,
            fingerprint_sha256(&mutated_key),
            "single-bit seed flip must change the SSH public-key fingerprint"
        );
    }
}
