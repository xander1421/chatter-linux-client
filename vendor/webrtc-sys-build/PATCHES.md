# WebRTC build helper 0.3.18

This copy retains the SDK release `webrtc-51ef663` required by
`android/bootstrap-webrtc.py` and the exact build helper pin in
`crates/chatter-ui/Cargo.toml`. The only change to the published code and
manifest is the `zip` dependency in Cargo.toml. The workspace resolves this
directory through `[patch.crates-io]`.

## Source

- [Crate archive](https://static.crates.io/crates/webrtc-sys-build/webrtc-sys-build-0.3.18.crate) with SHA-256
  `7d46da6b5a5cbd091fae0400f77189f4ca4807c0d9442b85838a584f28720570`
- [Upstream revision](https://github.com/livekit/rust-sdks/tree/a4f41cdcae5214986ab4ac5a8cb8507e5cc7ee6e/webrtc-sys/build)
  recorded in `.cargo_vcs_info.json`. The Apache-2.0 LICENSE and NOTICE
  come from that repository. The workspace provides the lockfile.

## Dependency change

The SDK downloader calls `ZipArchive::extract`. Version 0.6.6 had six
findings in the local Cargo audit. This patch selects 9.9.0 with default
features disabled and `deflate-flate2-zlib-rs` enabled. The original
`src/lib.rs` is byte-identical, including the SDK tag, URL and layout.
Upgrading the helper to 0.3.20 would also change the SDK release.

Use `cargo update --workspace --offline` from the workspace root when
resolving this patch against a populated cache. A targeted update with
the pinned nightly also rewrote unrelated multi-version dependencies.
Regenerate bundled notices with `python3 scripts/gen_third_party_notices.py`.

## Verification

Run `python3 -B android/test_bootstrap_webrtc.py` for the Android release
and layout checks. With the Linux host build of this helper, a fresh
`download_webrtc()` into an empty directory produced a `lib/libwebrtc.a`
matching the cached Linux x64 release byte for byte. Its SHA-256 was
`9e377235c75d5f8992202187216187644b00a1bc71aa05f93841f8559b09281a`.
This is a comparison of two local copies, not a release signature.

## Removal

Remove the path patch and this directory together when upgrading LiveKit
to a compatible SDK release that resolves a patched zip version. Review the
chatter-ui pin, Android release tag and archive layout fixtures together.
