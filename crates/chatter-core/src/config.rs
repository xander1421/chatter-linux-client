//! Application configuration.
//!
//! Contains hardcoded security-critical values that must be baked into the binary.
//!
//! # Trust Root Key Security Model
//!
//! Following Signal's security model, the sealed-sender trust root public key
//! is baked into the binary. A sender certificate that does not verify under it
//! is worthless, so a malicious server cannot mint a certificate binding an
//! arbitrary UUID to an identity key it controls.
//!
//! Selection is by an EXPLICIT build feature that DEFAULTS TO PRODUCTION. It is
//! deliberately NOT keyed on `debug_assertions`: `android/build-android.sh` is
//! the only Android build path in the tree and builds debug on purpose, and
//! `[profile.release-dev]` forces `debug-assertions` back on — under the old
//! scheme both silently shipped the insecure key.
//!
//! - **Default** (`cargo build`, `cargo build --release`, everything CI does):
//!   the production trust root, taken at compile time from the
//!   `CHATTER_TRUST_ROOT_PUBLIC_KEY_HEX` environment variable (64 hex chars =
//!   32 raw bytes, no `0x05` prefix). If that variable is unset the binary
//!   builds but PANICS the moment anything needs the trust root — which is
//!   during `SignalService` construction, i.e. at startup.
//! - **`--features dev-trust-root`**: the development trust root matching the
//!   local docker-compose Vault. Its private key is SHA-256 of a public string
//!   documented in `deploy/vault/init-and-unseal.sh`, so this build trusts
//!   certificates anyone can forge. Local development only.
//!
//! Configuring production:
//!
//! ```sh
//! CHATTER_TRUST_ROOT_PUBLIC_KEY_HEX=<64 hex chars> cargo build --release
//! ```
//!
//! The value is the public half of the sealed-sender TRUST ROOT. The server
//! never holds the root's private key: Vault has one secret,
//! `sealed-sender/server-certificate` (a ServerCertificate the root signed
//! offline with `cmd/sealed-sender-cert`, plus the intermediate's private key),
//! and the server signs sender certificates with the intermediate.
//! `scripts/provision-trust-root.sh` generates the root and writes this value
//! (hex) to `.env`; the secret's `trust_root_public_key` field carries it in
//! base64. A malformed value, or one equal to the dev key, fails the BUILD.

use libsignal_protocol::PublicKey;

// Dedicated release-update signing anchor. Never share this key with the
// sealed-sender, KT, or TLS trust roots: it authorizes executable code.
const DEV_RELEASE_UPDATE_PUBLIC_KEY_BYTES: [u8; 32] = [
    0xca, 0x2e, 0xfc, 0x2c, 0x41, 0x86, 0xcd, 0xcd, 0xf2, 0x9f, 0xab, 0xe4, 0xf3, 0x39, 0x75, 0xdd,
    0x46, 0x72, 0xbc, 0x2e, 0x09, 0x46, 0x9a, 0x42, 0x59, 0x5a, 0x86, 0x4f, 0xca, 0x39, 0x79, 0x5a,
];

#[cfg(feature = "dev-trust-root")]
pub const RELEASE_UPDATE_PUBLIC_KEY_BYTES: [u8; 32] = DEV_RELEASE_UPDATE_PUBLIC_KEY_BYTES;

#[cfg(not(feature = "dev-trust-root"))]
pub const RELEASE_UPDATE_PUBLIC_KEY_BYTES: [u8; 32] = match option_env!(
    "CHATTER_RELEASE_UPDATE_PUBLIC_KEY_HEX"
) {
    Some(hex) => decode_hex32(hex),
    None if cfg!(test) || cfg!(feature = "insecure-test-anchors") => {
        DEV_RELEASE_UPDATE_PUBLIC_KEY_BYTES
    }
    None => panic!(
        "no release-update public key is baked into this build; provision CHATTER_RELEASE_UPDATE_PUBLIC_KEY_HEX or use --features dev-trust-root for local development"
    ),
};

#[cfg(all(
    not(feature = "dev-trust-root"),
    not(test),
    not(feature = "insecure-test-anchors")
))]
const _: () = {
    let mut same = true;
    let mut i = 0;
    while i < 32 {
        if RELEASE_UPDATE_PUBLIC_KEY_BYTES[i] != DEV_RELEASE_UPDATE_PUBLIC_KEY_BYTES[i] {
            same = false;
        }
        i += 1;
    }
    assert!(
        !same,
        "production update key is the public development key; use a provisioned release-update key"
    );
};

// ─── Group send endorsement server key ─────────────────────────────────────

/// zkgroup `ServerPublicParams` the development group send seed
/// (SHA-256("chatter-dev-group-send-params-v1"), deploy/vault/init-and-unseal.sh)
/// derives to: `go run ./cmd/group-send-params`. Anyone can issue endorsements
/// under it.
const DEV_GROUP_SEND_PUBLIC_PARAMS_HEX: &str = "0054dd0b149bef604f602b36a8509175d6e9d8a9a607ec43e71ad45776c2bb124cbed09df326bf18172300b786942349a45ed56afb7eac22c8b5075bf1ff135845b40b8401fa086933c9825624daaf7d64225d64238fa4b925f50ec009552f687a22fd286d689da6dcafd5344c94d13dfdd8129b9763bebe591c713a50b0338b567a8b495cd81d103127e9c3f7f8a65861fba73114e8b7894c813ce3a674e31731a4c75fe758a2ddba8921b647df92d4b7f182964a7cd6a1f9bedd77323bd7a836e8c8d9fb5cde6546391e5144bf1343bdca8b8e40f3990fc1b2ab13ccd7f9367f82db2aa79e2affe043c55fdea5d692e0b79081e3151d469fa45d14e029fb31489466b273f3b0fb9ce47223d3daa7a4ba7b53e412df7b2277b9f9cffa04c6cc22c0abcefc9cfe7782927b1abab1f9462f2760d4aa3bd0c8927a32b2233236105502a52c726407f300e625411d7ca12f07bc43b1f7d37b235c0a15b467ce712001ba8a7e600ce6650dea91eec52addbffa9ec15a2f2a81708ed9bf8d452f1a87558a7101ec07625c8e005d382f7a33a2e7f55f3680d99bb1e2e2c84bf29449a31fb4d2d6caa05d72e3b1850610d765c6f68e09020261eef92276505ccb2ac59e569a8f1a12fce15247b002fd88626ee55ddd45bba1ec1635040f6aec6bb2dcef29a850800e0459cc6390da06c4cada9eeb6d39fb8bcf4c2435cad56b6c92830f2c1440921010ec737e88378bfa6169efa9f246c99fa7194fb9a7176a63572984222ee99ff2971fa98822185e7c15d72d13656f4b5a51166446bb282fab4130b3564ad7453c7ebbb6a1a0a4a9f40dab0ac9b54236da02478209ba1f0712acd18e1a8431b51943e8ee069e4a77ec3177a5745b479141df0f9929b9467ce7715b8b053431d5e5d1f16ad634812532b66a99f57ccd4bfc1990bab1b1698348f476165d";

/// The zkgroup server public params group send endorsements must verify under
/// (crypto/group_send.rs). Pinned so the server cannot issue one member
/// endorsements under a key of its own and so tell that member's sends apart.
#[cfg(feature = "dev-trust-root")]
pub const GROUP_SEND_PUBLIC_PARAMS_HEX: &str = DEV_GROUP_SEND_PUBLIC_PARAMS_HEX;

#[cfg(not(feature = "dev-trust-root"))]
pub const GROUP_SEND_PUBLIC_PARAMS_HEX: &str = match option_env!(
    "CHATTER_GROUP_SEND_PUBLIC_PARAMS_HEX"
) {
    Some(hex) => hex,
    None if cfg!(test) || cfg!(feature = "insecure-test-anchors") => {
        DEV_GROUP_SEND_PUBLIC_PARAMS_HEX
    }
    None => panic!(
        "no group send public params are baked into this build; provision CHATTER_GROUP_SEND_PUBLIC_PARAMS_HEX or use --features dev-trust-root for local development"
    ),
};

#[cfg(all(
    not(feature = "dev-trust-root"),
    not(test),
    not(feature = "insecure-test-anchors")
))]
const _: () = {
    let (a, b) = (
        GROUP_SEND_PUBLIC_PARAMS_HEX.as_bytes(),
        DEV_GROUP_SEND_PUBLIC_PARAMS_HEX.as_bytes(),
    );
    let mut same = a.len() == b.len();
    let mut i = 0;
    while same && i < a.len() {
        // ASCII case-fold: hex digits compare equal in either case.
        if a[i] | 0x20 != b[i] | 0x20 {
            same = false;
        }
        i += 1;
    }
    assert!(
        !same,
        "production group send params are the public development params; provision CHATTER_GROUP_SEND_PUBLIC_PARAMS_HEX"
    );
};

// ─── Release transparency (Sigstore Rekor) ─────────────────────────────────
//
// Every release artifact must be logged in Rekor before a client installs it
// (docs/IN-APP-UPDATER.md "Transparency"). Two pins, both uncompressed SEC1
// P-256 points (65 bytes):
//
// - the Rekor LOG key that signs checkpoints and signed entry timestamps. Not a
//   secret and not provisioned: production pins the public-good instance
//   rekor.sigstore.dev (fetched from /api/v1/log/publicKey on 2026-11-13);
//   `dev-trust-root` pins a dev log key whose private scalar is
//   SHA-256("chatter-dev-rekor-log-v1"), used by `publish-update.py
//   --test-dev-seed`'s mock log.
// - the release TRANSPARENCY key that signs the hashedrekord entry. Its scalar
//   is SHA-256("chatter-release-transparency-p256-v1" || release-update seed),
//   so it needs no extra Vault secret; pinning it is what lets a monitor find
//   every Chatter release in the public log by key.

/// rekor.sigstore.dev log key (SPKI SHA-256 = its logID
/// c0d23d6ad406973f9559f3ba2d1ca01f84147d8ffc5b8445c224f98b9591801d).
pub const PUBLIC_GOOD_REKOR_LOG_PUBLIC_KEY: [u8; 65] = decode_hex65(
    "04d86d98fb6b5a6dd4d5e41706881231d1af5f005c2b9016e62d21ad92ce0bdea5fac98634cee7c19e10bc52bfe2cb9e468563fff40fdb6362e10b7d0cf7e458b7",
);

/// Dev log key; the private scalar is SHA-256 of a public string.
pub const DEV_REKOR_LOG_PUBLIC_KEY: [u8; 65] = decode_hex65(
    "040a37b2ed0b074e38e90ee756402a247b2e7fcd1e1ea9c742d0251b21a65e86098386c5d5664dbee0ca3fca52ac484041d120acb3b200da9f13151372cf53cd53",
);

#[cfg(not(feature = "dev-trust-root"))]
pub const REKOR_LOG_PUBLIC_KEY: [u8; 65] = PUBLIC_GOOD_REKOR_LOG_PUBLIC_KEY;

#[cfg(feature = "dev-trust-root")]
pub const REKOR_LOG_PUBLIC_KEY: [u8; 65] = DEV_REKOR_LOG_PUBLIC_KEY;

/// Pinned Rekor shard rotation list, oldest first: the checkpoint origin lines
/// (`{hostname} - {tree ID}`) a release entry may come from. A device moves
/// only forward through it (`update::rekor::check_consistency`). Add Sigstore's
/// next shard here before it goes live; a shard missing from this list cannot
/// deliver updates to this build. Never remove a retired shard: a device whose
/// stored checkpoint names an unlisted origin refuses every update, because
/// its order against the listed shards is unknown. Mirrored in `scripts/publish-update.py`
/// (server repo) `PUBLIC_REKOR_ORIGINS`.
pub const PUBLIC_GOOD_REKOR_ORIGINS: &[&str] = &[
    "rekor.sigstore.dev - 1193050959916656506",
    "rekor.sigstore.dev - 4550998590437189948",
];

/// Origin of `publish-update.py --test-dev-seed`'s mock log (`DEV_LOG_ORIGIN`).
pub const DEV_REKOR_ORIGINS: &[&str] = &["chatter-dev-rekor - 1"];

#[cfg(not(feature = "dev-trust-root"))]
pub const REKOR_ORIGINS: &[&str] = PUBLIC_GOOD_REKOR_ORIGINS;

#[cfg(feature = "dev-trust-root")]
pub const REKOR_ORIGINS: &[&str] = DEV_REKOR_ORIGINS;

/// Derived from the development release-update seed.
const DEV_RELEASE_TRANSPARENCY_PUBLIC_KEY: [u8; 65] = decode_hex65(
    "045c988a4c22744d60f5bf4ce414a33b51d7f467600ba1fbec3a1fad12d25c70b5ad2478b1ce8b4955dc9d933f1139c82403b3ddec0dab33d6ef10d97ce120cac7",
);

#[cfg(feature = "dev-trust-root")]
pub const RELEASE_TRANSPARENCY_PUBLIC_KEY: [u8; 65] = DEV_RELEASE_TRANSPARENCY_PUBLIC_KEY;

#[cfg(not(feature = "dev-trust-root"))]
pub const RELEASE_TRANSPARENCY_PUBLIC_KEY: [u8; 65] = match option_env!(
    "CHATTER_RELEASE_TRANSPARENCY_PUBLIC_KEY_HEX"
) {
    Some(hex) => decode_hex65(hex),
    None if cfg!(test) || cfg!(feature = "insecure-test-anchors") => {
        DEV_RELEASE_TRANSPARENCY_PUBLIC_KEY
    }
    None => panic!(
        "no release-transparency public key is baked into this build; provision CHATTER_RELEASE_TRANSPARENCY_PUBLIC_KEY_HEX or use --features dev-trust-root for local development"
    ),
};

#[cfg(all(
    not(feature = "dev-trust-root"),
    not(test),
    not(feature = "insecure-test-anchors")
))]
const _: () = {
    let mut same = true;
    let mut i = 0;
    while i < 65 {
        if RELEASE_TRANSPARENCY_PUBLIC_KEY[i] != DEV_RELEASE_TRANSPARENCY_PUBLIC_KEY[i] {
            same = false;
        }
        i += 1;
    }
    assert!(
        !same,
        "production release-transparency key is the public development key; use the key derived from the provisioned release-update seed"
    );
};

const fn decode_hex65(hex: &str) -> [u8; 65] {
    let bytes = hex.as_bytes();
    assert!(
        bytes.len() == 130 && bytes[0] == b'0' && bytes[1] == b'4',
        "a P-256 anchor must be 130 hex characters: an uncompressed SEC1 point (04 || x || y)"
    );
    let mut out = [0u8; 65];
    let mut i = 0;
    while i < 65 {
        out[i] = anchor_nibble(bytes[i * 2]) * 16 + anchor_nibble(bytes[i * 2 + 1]);
        i += 1;
    }
    out
}

const fn anchor_nibble(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => panic!("a P-256 anchor contains a non-hex character"),
    }
}

// ─── Sealed sender trust root ──────────────────────────────────────────────

/// Public half of the development trust root that signed the development
/// ServerCertificate `deploy/vault/init-and-unseal.sh` stores when
/// `VAULT_GENERATE_KEYS` is not `true`.
///
/// Base64: `yknZaqZBfXJLRTHfxsvcjikbUjHKrAiKMJLeUSC+aDM=`
///
/// The matching PRIVATE key is SHA-256 of a public string documented in that
/// script, so this key authenticates nobody. Kept here so the production path can refuse to equal
/// it, and so `--features dev-trust-root` can select it on purpose.
const DEV_TRUST_ROOT_BYTES: [u8; 32] = [
    0xca, 0x49, 0xd9, 0x6a, 0xa6, 0x41, 0x7d, 0x72, 0x4b, 0x45, 0x31, 0xdf, 0xc6, 0xcb, 0xdc, 0x8e,
    0x29, 0x1b, 0x52, 0x31, 0xca, 0xac, 0x08, 0x8a, 0x30, 0x92, 0xde, 0x51, 0x20, 0xbe, 0x68, 0x33,
];

/// The trust root a SHIPPABLE artifact of this build would pin — the cdylib,
/// a binary, anything a downstream crate links. `None` means none is
/// configured, which is a startup panic, not a silent downgrade.
///
/// This is the value the security property is about, and the one
/// `dev_trust_root_requires_explicit_feature` asserts on.
#[cfg(feature = "dev-trust-root")]
const SHIPPED_TRUST_ROOT_BYTES: Option<[u8; 32]> = Some(DEV_TRUST_ROOT_BYTES);

/// The trust root a SHIPPABLE artifact of this build would pin. See above.
#[cfg(not(feature = "dev-trust-root"))]
const SHIPPED_TRUST_ROOT_BYTES: Option<[u8; 32]> =
    match option_env!("CHATTER_TRUST_ROOT_PUBLIC_KEY_HEX") {
        Some(hex) => Some(decode_hex32(hex)),
        None => None,
    };

/// The trust root this build actually uses.
///
/// Identical to [`SHIPPED_TRUST_ROOT_BYTES`] except that chatter-core's own
/// unit-test harness falls back to the dev key, so running `cargo test` does
/// not require every developer to export a production key. `cfg(test)` is set
/// ONLY when rustc compiles this crate's test harness — never for the cdylib,
/// a binary, or a downstream crate — so unlike `debug_assertions` it cannot
/// leak an insecure key into anything shippable.
pub const TRUST_ROOT_PUBLIC_KEY_BYTES: Option<[u8; 32]> = match SHIPPED_TRUST_ROOT_BYTES {
    Some(configured) => Some(configured),
    None if cfg!(test) || cfg!(feature = "insecure-test-anchors") => Some(DEV_TRUST_ROOT_BYTES),
    None => None,
};

/// Fail the BUILD when no trust root is configured, not the first session.
///
/// Without this the build succeeds and `TRUST_ROOT_PUBLIC_KEY` panics on first
/// use inside a `LazyLock` — so an unprovisioned artifact ships, installs, and
/// dies on the user's machine instead of on the machine that built it. The KT
/// tree-head anchor below already fails at compile time; this makes the two
/// pinned keys behave the same way, which is the whole point of having one
/// provisioning step for both.
///
/// `cfg(test)` / `feature = "insecure-test-anchors"` are excluded because those
/// harnesses legitimately fall back to the dev key above. That carve-out used
/// to be keyed on `feature = "testing"`, which exists to widen accessors and is
/// composed into ordinary builds by the Makefile — so it disarmed this guard,
/// and the three below, in release builds too (ANCHOR-TESTING). The feature it
/// names now does nothing else, and build.rs refuses it in a release profile.
#[cfg(all(
    not(feature = "dev-trust-root"),
    not(test),
    not(feature = "insecure-test-anchors")
))]
const _: () = {
    assert!(
        TRUST_ROOT_PUBLIC_KEY_BYTES.is_some(),
        "no sealed-sender trust root is baked into this build.\n\n\
         Sender certificates could not be verified against anything, so this \
         binary would panic at startup.\n\n\
         Build with the production key:\n\n  \
         CHATTER_TRUST_ROOT_PUBLIC_KEY_HEX=<64 hex chars> cargo build --release\n\n\
         Generate it with `make provision-keys` in the server repo.\n\n\
         For local development only, build with --features dev-trust-root."
    );
};

/// GRA-249, enforced at build time: a production build must not be handed the
/// publicly-known development key.
#[cfg(not(feature = "dev-trust-root"))]
const _: () = {
    match SHIPPED_TRUST_ROOT_BYTES {
        Some(configured) => {
            let mut i = 0;
            let mut same = true;
            while i < 32 {
                if configured[i] != DEV_TRUST_ROOT_BYTES[i] {
                    same = false;
                }
                i += 1;
            }
            assert!(
                !same,
                "CHATTER_TRUST_ROOT_PUBLIC_KEY_HEX is the publicly-known development \
                 trust root, whose private key is derivable from deploy/vault/init-and-unseal.sh. \
                 Use --features dev-trust-root if that is what you meant."
            );
        }
        None => {}
    }
};

/// Decode 64 hex characters into 32 bytes at compile time. A wrong length or a
/// non-hex character is a build failure, not a runtime surprise.
#[cfg(not(feature = "dev-trust-root"))]
const fn decode_hex32(hex: &str) -> [u8; 32] {
    let bytes = hex.as_bytes();
    assert!(
        bytes.len() == 64,
        "CHATTER_TRUST_ROOT_PUBLIC_KEY_HEX must be exactly 64 hex characters (32 bytes)"
    );
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = hex_nibble(bytes[i * 2]) * 16 + hex_nibble(bytes[i * 2 + 1]);
        i += 1;
    }
    out
}

#[cfg(not(feature = "dev-trust-root"))]
const fn hex_nibble(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => panic!("CHATTER_TRUST_ROOT_PUBLIC_KEY_HEX contains a non-hex character"),
    }
}

/// What the owner must do when the trust root was never provisioned. This is
/// the whole failure mode: the binary links, then dies here.
const MISSING_TRUST_ROOT: &str = "\n\
    ==============================================================================\n\
    FATAL: no sealed-sender trust root is baked into this build.\n\
    \n\
    Sender certificates cannot be verified, so every sealed-sender message would\n\
    have to be either rejected or trusted blindly. Refusing to run.\n\
    \n\
    To fix, rebuild with the production trust root public key:\n\
    \n\
      CHATTER_TRUST_ROOT_PUBLIC_KEY_HEX=<64 hex chars> cargo build --release\n\
    \n\
    That value is the public half of the sealed-sender TRUST ROOT, which signs\n\
    the server's certificate OFFLINE (cmd/sealed-sender-cert); the server holds\n\
    only `sealed-sender/server-certificate` in Vault (certificate + intermediate\n\
    key; `trust_root_public_key` there is base64, hex here). Provision it with\n\
    ./scripts/provision-trust-root.sh, which writes this value to .env.\n\
    Client and server MUST be built/provisioned from the same trust root.\n\
    \n\
    For local development against the docker-compose Vault, build with\n\
    `--features dev-trust-root` instead. That key's PRIVATE half is derivable from\n\
    this repository and anyone can forge certificates under it — never ship it.\n\
    ==============================================================================\n";

/// Parsed trust root public key for use with libsignal.
///
/// Panics on first use if the build has no trust root configured — see
/// [`MISSING_TRUST_ROOT`]. First use is `SignalService::new`, so this surfaces
/// at startup rather than mid-conversation.
pub static TRUST_ROOT_PUBLIC_KEY: std::sync::LazyLock<PublicKey> = std::sync::LazyLock::new(|| {
    let bytes = match TRUST_ROOT_PUBLIC_KEY_BYTES {
        Some(bytes) => bytes,
        None => panic!("{}", MISSING_TRUST_ROOT),
    };
    // libsignal's 33-byte wire format: 0x05 (Curve25519) || key.
    let mut serialized = [0u8; 33];
    serialized[0] = 0x05;
    let mut i = 0;
    while i < 32 {
        serialized[i + 1] = bytes[i];
        i += 1;
    }
    PublicKey::deserialize(&serialized)
        .expect("trust root is not a valid Curve25519 point - check the configured key")
});

// ─── TLS root CA (private-PKI transport pin, §8) ───────────────────────────
//
// Signal's transport model, ported: the client trusts ONLY this CA for its own
// hostname-TLS endpoints — the direct gRPC channel and the anonymous HTTP path
// over Tor — and NEVER the operating-system / webpki root store. A rogue or
// mis-issued *public* CA certificate therefore cannot MITM the transport, the
// way it can with system-root trust. Onion endpoints are self-authenticating by
// their `.onion` address (the address IS the key) and carry no TLS certificate,
// so they need nothing here.
//
// Unlike the sealed-sender trust root and the KT tree head (32-byte curve keys),
// the anchor is a full X.509 CA certificate: we pin the CA, not a leaf SPKI —
// exactly as Signal does — so the server can rotate its TLS leaf freely as long
// as the new leaf still chains to this CA. No client rebuild per rotation, and
// no SPKI-leaf pin that would break on one. Same provisioning story as the two
// pinned keys: a dev build embeds a committed placeholder; a non-dev build must
// supply the real CA at build time or fail to compile.

/// Test-only placeholder CA (committed, INSECURE, and keyless — its private
/// key was never saved, so it can sign nothing). Used ONLY by `cargo test` /
/// `--features testing`, which never open a real TLS connection and just need
/// a non-empty trust store to satisfy the type. There is no plaintext server
/// mode to fall back to anymore — every real build, dev-trust-root included,
/// needs a CA whose private key actually exists.
const DEV_TLS_ROOT_CA_PEM: &str = include_str!("../assets/dev_tls_root_ca.pem");

/// The TLS CA a SHIPPABLE artifact of this build would pin. `None` means none
/// is configured — a build failure below, not a silent fall-through to system
/// roots. Same for every build, `dev-trust-root` included: TLS is required in
/// every environment now, so there is no dev/prod split here the way the
/// sealed-sender trust root and KT tree head still have one (those two stay
/// insecure-by-default under `dev-trust-root`; this one cannot, because the
/// keyless placeholder CA can't authenticate anything and the server it would
/// need to front — a plaintext dev loop — no longer exists).
/// The server's Tor v3 `.onion`, pinned into the build (`CHATTER_ONION_ADDR`
/// at compile time: a bare `<hash>.onion` or a full `http://<hash>.onion:443`).
/// Anon mode routes the whole client over Tor to this address only. Pinned,
/// not read from the runtime environment, so a compromised environment cannot
/// redirect anon-mode users to an attacker's onion (docs/ONION_DEPLOYMENT.md
/// §5). `None` (unset or empty): anon mode cannot hide the network location
/// and says so.
pub const PINNED_ONION_ADDR: Option<&str> = match option_env!("CHATTER_ONION_ADDR") {
    Some(addr) if !addr.is_empty() => Some(addr),
    _ => None,
};

const SHIPPED_TLS_ROOT_CA_PEM: Option<&str> = option_env!("CHATTER_TLS_ROOT_CA_PEM");

/// The TLS trust anchor this build actually uses. `cfg(test)` / `feature =
/// "testing"` fall back to the dev placeholder so `cargo test` needs no
/// provisioning — identical posture to the sealed-sender trust root above, and
/// safe for the same reason (`cfg(test)` is set only for this crate's own test
/// harness, never for a shippable artifact).
pub const TLS_ROOT_CA_PEM: Option<&str> = match SHIPPED_TLS_ROOT_CA_PEM {
    // An empty `CHATTER_TLS_ROOT_CA_PEM` reaches `option_env!` as `Some("")`,
    // which would satisfy an `is_some()` guard while baking in NO trust anchor —
    // every hostname-TLS connection would then fail at runtime. Treat empty as
    // unconfigured so the build-time guard below rejects it (or test/testing
    // falls back to the dev CA), never the user's first handshake.
    Some(pem) if !pem.is_empty() => Some(pem),
    _ if cfg!(test) || cfg!(feature = "insecure-test-anchors") => Some(DEV_TLS_ROOT_CA_PEM),
    _ => None,
};

/// Fail the BUILD when no TLS CA is provisioned for a shippable artifact —
/// `dev-trust-root` included; TLS is mandatory in every environment, not just
/// production. Because the client trusts ONLY the pinned CA (never system
/// roots), an unprovisioned build would reject every hostname-TLS connection
/// at runtime — so, like the sealed-sender trust root, this must fail on the
/// machine that builds it, not the user's.
#[cfg(all(not(test), not(feature = "insecure-test-anchors")))]
const _: () = {
    assert!(
        TLS_ROOT_CA_PEM.is_some(),
        "no TLS root CA is baked into this build.\n\n\
         The client trusts ONLY the pinned chatter CA for its gRPC and anonymous \
         HTTP endpoints (never the system roots), so without one every TLS \
         connection would fail at runtime. This applies to --features \
         dev-trust-root too -- there is no plaintext server mode to fall back \
         to; TLS is required in every environment.\n\n\
         For local development: run ./create-certs.sh, then build with\n\n  \
         CHATTER_TLS_ROOT_CA_PEM=\"$(cat ../certs/server.crt)\" cargo build --features dev-trust-root\n\n\
         For a shippable build, use your server's real CA certificate instead \
         of the local dev one, and drop --features dev-trust-root."
    );
};

// ─── Key Transparency tree-head signing key (pinned) ───────────────────────
//
// The KT server signs each libsignal tree head with an Ed25519 key; the client
// pins its PUBLIC key here, exactly as it pins TRUST_ROOT_PUBLIC_KEY for
// sealed-sender certificates. A signed tree head whose signature does not
// verify under this key is worthless, so a malicious server cannot forge a
// tree head that commits to an identity key it controls.
//
// This is the raw 32-byte Ed25519 public key (NO 0x05 prefix — that prefix is a
// libsignal Curve25519 convention; KT tree heads are plain RFC-8032 Ed25519,
// matching the Go server's github.com/cloudflare/circl/sign/ed25519 signer).
//
// Development key (server logs it loudly at boot, service.go:41):
//   "Public key: 88ad412806054a7534e1b9deb42ef249bd7c92709f5bebf1d6be7b0e40926f72"
//
// PHASE 3 TODO (Vault prod signing key): production deployments must move the KT
// tree-head signing key into Vault and replace the release bytes below with the
// corresponding public key (mirroring the GRA-249 fix for TRUST_ROOT). Until
// then the server itself runs on the well-known dev key (CHATTER_KT_ALLOW_DEV_KEY),
// so both build profiles pin the same key.
/// The well-known DEVELOPMENT tree-head key. Its private half is derived from
/// `devSigningSeedPhrase` in the server's `signingkey.go` — a seed phrase in
/// source, so anyone with either repository can sign a tree head that this key
/// verifies. It is only ever pinned under the `dev-trust-root` feature.
const DEV_KT_TREE_HEAD_BYTES: [u8; 32] = [
    0x88, 0xad, 0x41, 0x28, 0x06, 0x05, 0x4a, 0x75, 0x34, 0xe1, 0xb9, 0xde, 0xb4, 0x2e, 0xf2, 0x49,
    0xbd, 0x7c, 0x92, 0x70, 0x9f, 0x5b, 0xeb, 0xf1, 0xd6, 0xbe, 0x7b, 0x0e, 0x40, 0x92, 0x6f, 0x72,
];

/// The pinned key-transparency tree-head signing key.
///
/// Sourced exactly like `SHIPPED_TRUST_ROOT_BYTES`, and for the same reason: a
/// key that can only be changed by editing source is a key nobody rotates. Set
/// `CHATTER_KT_TREE_HEAD_PUBLIC_KEY_HEX` (64 hex chars) at build time to pin a
/// real one.
///
/// Chatter's libsignal KT configuration uses this key for the operator's
/// signed head, and the mailbox uses it to authenticate key manifests.
#[cfg(feature = "dev-trust-root")]
pub const KT_TREE_HEAD_PUBLIC_KEY_BYTES: [u8; 32] = DEV_KT_TREE_HEAD_BYTES;

#[cfg(not(feature = "dev-trust-root"))]
pub const KT_TREE_HEAD_PUBLIC_KEY_BYTES: [u8; 32] =
    match option_env!("CHATTER_KT_TREE_HEAD_PUBLIC_KEY_HEX") {
        Some(hex) => decode_hex32(hex),
        // Test harnesses fall back to the dev key so `cargo test` does not
        // require every developer to export a production one.
        //
        // `cfg(test)` covers this crate's unit tests. It does NOT cover the
        // integration tests in `tests/`, which link chatter-core as an ordinary
        // dependency with `cfg(test)` unset — hence
        // `feature = "insecure-test-anchors"`, whose only effect is this
        // fallback and which build.rs refuses to build in a release profile.
        //
        // Neither is `debug_assertions`, which the Android build path sets.
        None if cfg!(test) || cfg!(feature = "insecure-test-anchors") => DEV_KT_TREE_HEAD_BYTES,
        // No configured key. Falling back to the development key here is exactly
        // the defect this replaces, so the build stops instead.
        None => panic!(
            "no key-transparency tree-head key is baked into this build.\n\n\
             Signed tree heads cannot be verified against anything trustworthy.\n\n\
             Build with the production key:\n\n  \
             CHATTER_KT_TREE_HEAD_PUBLIC_KEY_HEX=<64 hex chars> cargo build --release\n\n\
             It is the public half of the Ed25519 key the KT server signs tree heads\n\
             with — see deploy/vault and the server's keytransparency signingkey.go.\n\n\
             For local development only, build with --features dev-trust-root."
        ),
    };

/// A non-dev build must not end up pinning the development tree-head key, even
/// if someone exports its hex by mistake. Mirrors the trust-root assertion.
#[cfg(all(
    not(feature = "dev-trust-root"),
    not(test),
    not(feature = "insecure-test-anchors")
))]
const _: () = {
    let mut i = 0;
    let mut same = true;
    while i < 32 {
        if KT_TREE_HEAD_PUBLIC_KEY_BYTES[i] != DEV_KT_TREE_HEAD_BYTES[i] {
            same = false;
        }
        i += 1;
    }
    assert!(
        !same,
        "CHATTER_KT_TREE_HEAD_PUBLIC_KEY_HEX is the publicly-known development \
         tree-head key, whose private half derives from a seed phrase in source. \
         Provision a real key or build with --features dev-trust-root."
    );
};

// ─── KT query-privacy VRF public key (Phase 3b) ────────────────────────────
//
// The KT log's sparse-Merkle leaf key is now VRF_sk(user_id) — an ECVRF-
// EDWARDS25519-SHA512-TAI output — instead of SHA-256(user_id). This hides the
// user_id -> leaf-index mapping from an auditor scanning the public log while
// keeping it committed and verifiable. The client PINS the server's VRF PUBLIC
// key here and verifies the VRF proof in each search response under it, so a
// malicious server cannot substitute a different VRF key (which would let it
// answer with an arbitrary leaf). This is the raw 32-byte Ed25519-form VRF
// public key.
//
// Development key: derived from the well-known dev VRF seed
// SHA-256("chatter-dev-kt-vrf-v1") (keytransparency.LoadVRFKey). The server logs
// "KT query-privacy VRF key loaded" with this public key at boot.
//
// The DEVELOPMENT VRF key, derived from SHA-256("chatter-dev-kt-vrf-v1").
const DEV_KT_VRF_BYTES: [u8; 32] = [
    0x48, 0xaf, 0x97, 0x5f, 0xea, 0xba, 0x33, 0xea, 0x11, 0x0d, 0x4a, 0xb0, 0xc8, 0xf7, 0xa3, 0x8c,
    0x5c, 0x71, 0x22, 0xdb, 0x18, 0x5f, 0xf9, 0x49, 0x9b, 0x81, 0xe5, 0xe7, 0x4d, 0xa6, 0xec, 0x47,
];

/// The pinned KT query-privacy VRF public key.
///
/// Provisionable via `CHATTER_KT_VRF_PUBLIC_KEY_HEX`, matching the other two
/// pinned keys. Until 2026-08-03 this was a bare constant with the dev value and
/// a "PHASE 3b TODO" — and the server-side half was unreachable too:
/// `CHATTER_KT_VRF_SEED` was read by `LoadVRFKey` but set nowhere in
/// docker-compose, `.env.example`, `scripts/` or `deploy/`. So the documented
/// production path existed on neither side. `make provision-keys` now generates
/// it and emits both halves.
///
/// CRYPTO-6: this used to be the one anchor of the four that failed OPEN on both
/// halves — a missing value silently pinned the dev key here, and the server
/// silently signed with the matching dev seed. The old justification (the VRF
/// key's secrecy buys QUERY PRIVACY, not integrity, so degraded unlinkability
/// should not stop a build) understates two real failures:
///
///   - a shipped client that pins the dev key against a *provisioned* server
///     rejects every VRF proof, so KT verifies nothing at all — silently; and
///   - a deploy where both halves fall back runs on a world-known key, and
///     anyone with this repository can compute `user_id -> leaf index` and
///     de-anonymise the entire log.
///
/// So it now fails closed exactly like the tree-head key and the TLS root: no
/// provisioned value, no build. `make provision-keys` emits both halves.
#[cfg(feature = "dev-trust-root")]
pub const KT_VRF_PUBLIC_KEY_BYTES: [u8; 32] = DEV_KT_VRF_BYTES;

#[cfg(not(feature = "dev-trust-root"))]
pub const KT_VRF_PUBLIC_KEY_BYTES: [u8; 32] = match option_env!("CHATTER_KT_VRF_PUBLIC_KEY_HEX") {
    Some(hex) => decode_hex32(hex),
    // Same harness carve-out as the tree-head key above: `cargo test` must
    // not require a provisioned key. Never true for an application build.
    None if cfg!(test) || cfg!(feature = "insecure-test-anchors") => DEV_KT_VRF_BYTES,
    None => panic!(
        "no key-transparency VRF public key is baked into this build.\n\n\
             Each key transparency search includes a VRF proof binding the queried user ID\n\
             to the leaf index served. Pinned against the development key, that proof\n\
             either verifies nothing (dev server) or fails outright (real server), and\n\
             the log's user_id -> leaf-index mapping is public to anyone with this\n\
             repository.\n\n\
             Build with the production key:\n\n  \
             CHATTER_KT_VRF_PUBLIC_KEY_HEX=<64 hex chars> cargo build --release\n\n\
             It is printed by `make provision-keys` alongside the tree-head key.\n\n\
             For local development only, build with --features dev-trust-root."
    ),
};

/// A non-dev build must not end up pinning the development VRF key either.
/// Mirrors the tree-head assertion above.
#[cfg(all(
    not(feature = "dev-trust-root"),
    not(test),
    not(feature = "insecure-test-anchors")
))]
const _: () = {
    let mut i = 0;
    let mut same = true;
    while i < 32 {
        if KT_VRF_PUBLIC_KEY_BYTES[i] != DEV_KT_VRF_BYTES[i] {
            same = false;
        }
        i += 1;
    }
    assert!(
        !same,
        "CHATTER_KT_VRF_PUBLIC_KEY_HEX is the publicly-known development VRF key, \
         whose private half derives from a seed phrase in source. Provision a real \
         key or build with --features dev-trust-root."
    );
};

// ─── Shared constants ──────────────────────────────────────────────────────

/// Trust root key ID (matches server's key_id in Vault).
/// Used for key rotation coordination.
pub const TRUST_ROOT_KEY_ID: u32 = 1;

/// Messages fetched per page when loading a conversation or paging older
/// history. Single source of truth so the fetch limit and the `has_more`
/// check (`len >= MESSAGE_PAGE_SIZE`) can't drift apart.
pub const MESSAGE_PAGE_SIZE: i32 = 50;

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD as BASE64};

    /// The DEV trust root's private key is SHA-256 of a public string
    /// documented in `deploy/vault/init-and-unseal.sh`, so anyone can mint a sender
    /// certificate under it. Selecting it must require an explicit opt-in
    /// feature — a debug build must never silently become an insecure build.
    /// (`android/build-android.sh` is the only Android build path and builds
    /// debug on purpose; `[profile.release-dev]` used to force
    /// `debug-assertions` back on for the same reason.)
    #[test]
    #[cfg(not(feature = "dev-trust-root"))]
    fn dev_trust_root_requires_explicit_feature() {
        let dev_public = BASE64
            .decode("yknZaqZBfXJLRTHfxsvcjikbUjHKrAiKMJLeUSC+aDM=")
            .expect("known-good base64");
        // SHIPPED_, not TRUST_ROOT_PUBLIC_KEY_BYTES: the latter carries the
        // cfg(test) fallback, which by construction only exists inside this
        // very harness. The property under test is what a cdylib/binary pins.
        assert_ne!(
            SHIPPED_TRUST_ROOT_BYTES.as_ref().map(|b| &b[..]),
            Some(&dev_public[..]),
            "build selected the publicly-known dev trust root without the \
             `dev-trust-root` feature — sender certificates are forgeable"
        );
    }

    /// Opting in must actually get you the key the local dev Vault signs with,
    /// otherwise `--features dev-trust-root` is useless and someone will reach
    /// for `debug_assertions` again.
    #[test]
    #[cfg(feature = "dev-trust-root")]
    fn dev_trust_root_feature_selects_the_dev_vault_key() {
        let expected = "yknZaqZBfXJLRTHfxsvcjikbUjHKrAiKMJLeUSC+aDM=";
        let actual = BASE64.encode(SHIPPED_TRUST_ROOT_BYTES.expect("feature pins a key"));
        assert_eq!(actual, expected, "must match the docker-compose Vault key");
        // And it must parse — this is the LazyLock's only non-panicking path.
        let _ = TRUST_ROOT_PUBLIC_KEY.serialize();
    }

    /// Whatever the build configured, it must be a valid Curve25519 point in
    /// libsignal's 33-byte format. Unconfigured builds have nothing to check.
    #[test]
    fn configured_trust_root_is_a_valid_curve_point() {
        let Some(bytes) = TRUST_ROOT_PUBLIC_KEY_BYTES else {
            return;
        };
        let mut serialized = [0u8; 33];
        serialized[0] = 0x05;
        serialized[1..].copy_from_slice(&bytes);
        assert!(
            PublicKey::deserialize(&serialized).is_ok(),
            "Trust root key must be a valid Curve25519 point"
        );
    }

    /// The pinned TLS CA (§8) must be present in a test/dev build and be a
    /// structurally valid PEM certificate. Because the client trusts ONLY this
    /// CA (never system roots) on the gRPC and anon-HTTP paths, a missing,
    /// empty, or renamed asset would leave it trusting nothing and failing every
    /// handshake — catch that on this machine, not on a user's first connection.
    #[test]
    fn tls_root_ca_is_a_wellformed_pem_certificate() {
        let pem = TLS_ROOT_CA_PEM.expect("test/dev builds pin the committed dev CA");
        assert!(
            pem.contains("-----BEGIN CERTIFICATE-----"),
            "TLS_ROOT_CA_PEM is not a PEM certificate"
        );
        // Decode the DER body and confirm it opens with an ASN.1 SEQUENCE tag,
        // i.e. it is a real X.509 certificate rather than an empty/corrupt
        // placeholder. Cheap structural check, no X.509 parser dependency.
        let body: String = pem
            .lines()
            .skip_while(|l| !l.contains("BEGIN CERTIFICATE"))
            .skip(1)
            .take_while(|l| !l.contains("END CERTIFICATE"))
            .collect();
        let der = BASE64
            .decode(body.trim())
            .expect("CA PEM body must be valid base64");
        assert!(der.len() > 64, "DER certificate implausibly small");
        assert_eq!(
            der[0], 0x30,
            "DER certificate must begin with an ASN.1 SEQUENCE tag"
        );
    }

    /// ANCHOR-TESTING regression test.
    ///
    /// `--features chatter-core/testing` used to disarm all four fail-closed
    /// anchor guards. That feature exists to widen service accessors for the
    /// integration tests in `tests/`, and the Makefile composes it into
    /// ordinary builds (`check-features`, `test-rust`, `test-validated`), so a
    /// release build carrying it silently pinned the dev sealed-sender root,
    /// the dev TLS CA, the dev KT tree-head key and the dev VRF key — exactly
    /// the selection the guards exist to make impossible.
    ///
    /// Anchor selection now lives on its own feature. This reads this file's
    /// own source, because the property is about which cfg the guards are
    /// keyed on and no runtime value can observe that: inside this harness
    /// `cfg(test)` supplies the fallback either way.
    #[test]
    fn anchor_guards_are_not_keyed_on_the_accessor_feature() {
        let source = include_str!("config.rs");
        // Built, not written literally, so this scan does not match its own
        // source lines.
        let accessor_needle = format!("feature = {:?}", "testing");
        let anchor_needle = format!("feature = {:?}", "insecure-test-anchors");

        for (lineno, line) in source.lines().enumerate() {
            // Skip prose.
            if line.trim_start().starts_with("//") {
                continue;
            }
            assert!(
                !line.contains(&accessor_needle),
                "config.rs:{} keys an anchor on the accessor-widening feature: {}\n\n                 That feature is composed into ordinary builds, so this disarms a \
                 fail-closed trust anchor in release artifacts. Use \
                 `insecure-test-anchors`, which build.rs refuses in a release profile.",
                lineno + 1,
                line.trim()
            );
        }

        // And the fallback that does exist must be the named one, on all four
        // anchors: sealed-sender root, TLS CA, KT tree head, KT VRF.
        let occurrences = source
            .lines()
            .filter(|l| !l.trim_start().starts_with("//") && l.contains(&anchor_needle))
            .count();
        assert!(
            occurrences >= 8,
            "expected each of the four anchors to name the anchor-fallback feature \
             in both its fallback and its guard, found {occurrences} references"
        );
    }

    /// The two features must stay distinct in Cargo.toml as well: re-adding
    /// `insecure-test-anchors` to `testing`'s dependency list would restore the
    /// original defect without touching a single line of this file.
    #[test]
    fn accessor_feature_does_not_imply_the_anchor_fallback() {
        let manifest = include_str!("../Cargo.toml");
        let line = manifest
            .lines()
            .find(|l| l.trim_start().starts_with("testing ="))
            .expect("chatter-core must declare a `testing` feature");
        // It may forward `testing` to its own crates (mesh-noise's test
        // hooks); it must never name the anchor fallback.
        assert!(
            !line.contains("insecure-test-anchors"),
            "`testing` must stay an accessor-widening feature; it must not pull in `insecure-test-anchors`: {line}"
        );
        assert!(
            manifest.contains("insecure-test-anchors = []"),
            "the anchor fallback feature is missing from Cargo.toml"
        );
    }
}
