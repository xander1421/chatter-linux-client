# Production client packaging

## Android

The ordinary `android/build-android.sh [install]` invocation remains a local debug
build with version code `1`, version name `0.1.0`, existing debug signer and dev
install/tunnel behavior. Override metadata with `CHATTER_ANDROID_VERSION_CODE`
and `CHATTER_ANDROID_VERSION_NAME`. Codes must be decimal 1..2100000000 without
leading zeros; names are 1..64 ASCII letters/digits or `.`, `_`, `+`, `-`, beginning
with a digit. Both the shell and Gradle validate supplied values.

`RELEASE=1` is the production path. It defaults nothing: before any download or
build it refuses a missing or invalid input, `DEV_TRUST_ROOT`/`DEV_AUTO_REGISTER`
other than an explicit `0`, `MULTI_INSTANCE=1`, and the `install` argument (the
release path never installs over the developer app or opens dev tunnels).
Endpoint, pin and CA checks are shared with the Linux archive in
`check-release-inputs.sh`. After Gradle it runs `apksigner verify`, deletes and
refuses an APK signed by the Android debug certificate, prints the signer
certificate DN and SHA-256 digest, and writes `app-release.apk.sha256`.
`app/build.gradle.kts` refuses any direct release task without all four signing
values, so a release APK is never silently unsigned or debug-signed.

Operator inputs, all required unless marked optional:

| Input | Source |
|---|---|
| `CHATTER_ANDROID_VERSION_CODE` | greater than the last published code |
| `CHATTER_ANDROID_VERSION_NAME` | e.g. `1.0.0` |
| `CHATTER_SERVER_URL` (or `CHATTER_ANDROID_SERVER`, which wins on Android) | public `https://<dns-host>[:port]` RPC origin; no IP literal, localhost, `.local`/`.test`/`.internal`/example domains |
| `CHATTER_TLS_ROOT_CA_PEM` | provisioned private CA PEM (not expired, `CA:TRUE`, not the committed `dev_tls_root_ca.pem`) |
| `CHATTER_TRUST_ROOT_PUBLIC_KEY_HEX`, `CHATTER_KT_TREE_HEAD_PUBLIC_KEY_HEX`, `CHATTER_KT_VRF_PUBLIC_KEY_HEX`, `CHATTER_RELEASE_UPDATE_PUBLIC_KEY_HEX` | provisioned 32-byte hex pins, never the `scripts/anchors.sh` dev values |
| `CHATTER_RELEASE_TRANSPARENCY_PUBLIC_KEY_HEX` | provisioned uncompressed P-256 point (130 hex) that signs the release's Rekor entry; `make provision-keys` derives it from the release-update seed |
| `CHATTER_GROUP_SEND_PUBLIC_PARAMS_HEX` | provisioned zkgroup public params behind anonymous channel sends; `make provision-keys` derives them, never the `config.rs` `DEV_GROUP_SEND_PUBLIC_PARAMS_HEX` |
| `CHATTER_KEYSTORE` | release keystore file **outside** the repository |
| `CHATTER_KEYSTORE_PASSWORD`, `CHATTER_KEY_ALIAS`, `CHATTER_KEY_PASSWORD` | the established external signing setup |
| `CHATTER_NTFY_URL` (optional) | public HTTPS push edge or v3 onion; without it no push wake |
| `CHATTER_ONION_ADDR` (optional) | provisioned v3 `.onion`; used when `ONION=1` is set |
| `MESH`, `ONION` (optional, default `0` on `RELEASE=1`) | set to `1` to opt into BLE mesh or Tor onion transport in a release APK/AAB |

The anchors are resolved and cross-checked against the server by
`scripts/anchors.sh exec` (repository root), so the reproducible command is:

```sh
cd linux-client
ENV_FILE=.env.alpha ../scripts/anchors.sh exec env \
  RELEASE=1 DEV_TRUST_ROOT=0 DEV_AUTO_REGISTER=0 \
  CHATTER_ANDROID_VERSION_CODE=100 CHATTER_ANDROID_VERSION_NAME=1.0.0 \
  CHATTER_SERVER_URL=https://<provisioned-host> \
  ./android/build-android.sh
```

with the signing variables (and optional push/onion) already exported. Output:
`android/app/build/outputs/apk/release/app-release.apk` (sideload/smoke test)
and `android/app/build/outputs/bundle/release/app-release.aab` (the Google Play
upload; Play takes only bundles for a new app), each with a `.sha256`. The
script fails unless the bundle carries the APK's release certificate. The app
targets API 36, which Play has required for new apps and updates since
2026-08-31.
This neither creates nor rotates a signer, and does not provision anchors. Keep
the release keystore and its passwords backed up outside the repository:
losing them means no upgrade path for installed copies. The release APK has a
different signer from the developer debug APK, so it cannot install over it;
uninstall the debug build first (that erases its local data).

Checks are syntactic. They cannot prove the CA and pins match the running
production server, nor that `CHATTER_SERVER_URL` is the right host; run
`../scripts/anchors.sh check` against the target first.

## Linux x86_64 system-runtime archive

Export the existing public HTTPS RPC origin `CHATTER_SERVER_URL`, the
provisioned CA and pins listed above (the same `check-release-inputs.sh` gate), `CHATTER_LINUX_VERSION_CODE` and `CHATTER_LINUX_VERSION`, then run:

```sh
CHATTER_LINUX_VERSION_CODE=100 CHATTER_LINUX_VERSION=1.0.0 ./packaging/build-linux-release.sh
```

The entrypoint refuses absent inputs, known development public keys, placeholder
or local endpoints, malformed/expired CA certificates, dev switches, custom Rust
flags, and extra cargo arguments. It does not provision anchors, contact Vault,
or read a private key. Operators must establish that the supplied CA and public
pins match the actual production server; local syntax checks cannot prove that.
The existing Rust compile-time guards remain active.

It runs a locked release build with
`--no-default-features --features desktop,quic` by default
(full GStreamer decoding, LiveKit calls, desktop integration and QUIC/TCP
transports; `mesh` and `onion` are off by default to keep release builds fast
and lean — export `MESH=1` and/or `ONION=1` to opt in). When `ONION=1` is set,
secret chats and Shield also need the provisioned v3 `CHATTER_ONION_ADDR`
pinned; without it they fail closed and the script warns.
It checks the hostname shape rather than inventing one.
Public push configuration still uses `CHATTER_NTFY_URL`. The build targets
`x86_64-unknown-linux-gnu` and `target-cpu=x86-64` rather than `native`. The existing
mold and duplicate-definition linker arguments are preserved. C/C++ flags append
baseline `-march=x86-64 -mtune=generic`. Use a clean release environment without
per-target compiler overrides; separately supplied native libraries, including
prebuilt WebRTC, require their own CPU compatibility evidence. This is not proof
that arbitrary older glibc systems can run the output.

Output is under `target/linux-packages/`, with a checksum sidecar. The archive
contains the freshly built binary, desktop assets, runtime checker and these
instructions. It is a **system-runtime archive**, not an AppImage, Flatpak, `.deb`
or a portable bundle. No shared libraries or GStreamer plugins are bundled.
The existing `install-linux-user.sh` remains a developer convenience that copies
an arbitrary existing binary; it does not establish production admission.

### Destination runtime requirements

Use the same or a compatible distribution/glibc baseline as the release builder.
Install GStreamer 1.x core, base, good, bad and libav plugins, GL support and tools,
plus an audio backend (PulseAudio, or PipeWire with a GStreamer sink). Required
factories are encoded in `check-linux-runtime.sh`: appsrc/appsink, playback and
decode bins, audio/video converters, demuxers, Opus/Vorbis/VP8/VP9/H.264/AAC/GIF
decoders, and an audio sink. Additional formats require their codec plugins.

Common Debian/Ubuntu package names are `libgstreamer1.0-0`,
`libgstreamer-plugins-base1.0-0`, `gstreamer1.0-tools`,
`gstreamer1.0-plugins-base`, `gstreamer1.0-plugins-good`,
`gstreamer1.0-plugins-bad`, `gstreamer1.0-libav`, `gstreamer1.0-gl`, and
`gstreamer1.0-pulseaudio` (or `gstreamer1.0-pipewire`). Arch equivalents include
`gstreamer`, `gst-plugins-base`, `gst-plugins-good`, `gst-plugins-bad`, `gst-libav`
and the session audio service. Package availability and ABI versions must be
checked on the chosen release distribution. Build hosts additionally need the
matching development headers/pkg-config packages, Rust, clang and mold.

File dialogs use the desktop session's XDG FileChooser portal. Install
`xdg-desktop-portal`, a FileChooser backend for the desktop environment, and the
D-Bus shared library (`libdbus-1-3` on Debian/Ubuntu). The system-library checker
can run outside a graphical session.

After unpacking, run on the destination host before copying or launching:

```sh
./check-linux-runtime.sh ./bin/chatter-ui
```

This fails if a required factory or linked shared library is missing. It does
not initialize devices, open a keyring or prove calls. A graphical desktop,
working session D-Bus Secret Service keyring, graphics drivers and usable audio/
video devices are required separately. Preserve OS keyring use; do not disable
it to make an incomplete runtime appear ready. Live calls, media decoding and
server trust need coordinated final runtime verification.

Install the checked binary to your chosen user binary directory and assets to
its desktop/icon directories; rewrite `Exec=chatter-ui` in the desktop file to
the installed absolute binary path. Packaging does not launch or install it.
