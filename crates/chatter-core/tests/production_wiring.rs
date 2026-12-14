//! PRODUCTION WIRING — does the security control have a caller?
//!
//! The worst defects in this codebase were not wrong implementations. They were
//! *correct* implementations that nothing called:
//!
//!   * `accept_peer_identity_change` — merged and reported as the fix for the
//!     identity-change wedge while being unreachable from any shipped path.
//!   * the mesh announce trust policy — `evaluate_announce` sat with zero
//!     production callers, so peers in radio range were unauthenticated, while
//!     `announce.rs`'s own unit tests were a wall of green.
//!   * `verify_consistency_proof` — called only from `tests/validated.rs`, which
//!     is why V25 read as "the client verifies the log is append-only" when no
//!     client code did. Wired on 2026-08-03; the entry below is now `Wired`, and
//!     this file is what will notice if that caller ever disappears.
//!
//! Every one of those had passing unit tests. Unit tests prove a function does
//! what it says; they cannot prove anyone asks. Nothing in the suite failed when
//! the last production caller went away, so nothing reported it.
//!
//! This file closes that. It reads the crate sources, deletes `#[cfg(test)]`
//! blocks and comments, and counts real call sites. It is deliberately crude —
//! textual, not a call graph — because the alternative that exists today is
//! nothing at all, and the defect it catches is coarse: the caller count going
//! to zero.
//!
//! Two directions, both load-bearing:
//!
//!   `WIRED` — the control has a production caller and must keep one. Delete the
//!   call and this test goes red. This is the regression guard.
//!
//!   `DEAD` — the control has NO production caller today, and that is a KNOWN
//!   DEFECT recorded here rather than in a comment nobody reads. Wire one up and
//!   this test goes red too, on purpose: whoever fixes it is told to move the
//!   entry and correct the claim in `VALIDATED.md` / `CLAUDE.md`, so the docs
//!   cannot drift back out of step with the code. A green `DEAD` entry is not an
//!   endorsement — it is an open bug with a test holding its place.
//!
//! Runs with no server and no `INTEGRATION_TESTS`, unlike the V-series, which
//! skips silently when the stack is absent. The mesh entries (`MESH_TABLE`) are
//! checked only with `--features mesh`, the one build where their callers exist.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

// ============================================================================
// The table
// ============================================================================

/// What the entry asserts about a symbol's production call sites.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Expect {
    /// At least one production caller outside the defining file.
    Wired,
    /// Zero production callers outside the defining file — a recorded defect.
    Dead,
}

struct Entry {
    /// Function name, matched as `name(` after `#[cfg(test)]` and comments are
    /// stripped.
    symbol: &'static str,
    /// Path suffix of the file that DEFINES it. Call sites inside this file are
    /// not counted: a helper calling itself proves nothing about reachability
    /// from the shipped application.
    defined_in: &'static str,
    expect: Expect,
    /// What breaks in production if this entry's expectation flips.
    why: &'static str,
}

const TABLE: &[Entry] = &[
    // ---- Signal: key transparency ---------------------------------------
    Entry {
        symbol: "kt_anchor::search",
        defined_in: "chatter-core/src/services/signal/kt_anchor.rs",
        expect: Expect::Wired,
        why: "Identity verification passes the previously verified head and observations to libsignal.",
    },
    Entry {
        symbol: "kt_anchor::Pin::load",
        defined_in: "chatter-core/src/services/signal/kt_anchor.rs",
        expect: Expect::Wired,
        why: "Mailbox manifests use the same persisted baselines as identity searches.",
    },
    Entry {
        symbol: "ensure_session_with_bundle",
        defined_in: "chatter-core/src/services/signal/session/establish.rs",
        expect: Expect::Wired,
        why: "Anonymous prekey bundles go through the sending trust callback with a Tor verification route.",
    },
    Entry {
        symbol: "spawn_peer_verifier",
        defined_in: "chatter-core/src/services/signal/session/kt.rs",
        expect: Expect::Wired,
        why: "Client startup runs the durable verification worker that releases exact-key sends.",
    },
    Entry {
        symbol: "gossip::attach",
        defined_in: "chatter-core/src/services/signal/kt_anchor/gossip.rs",
        expect: Expect::Wired,
        why: "Pairwise encryption shares this device's signed KT head, so contacts can detect a split view.",
    },
    Entry {
        symbol: "record_peer_kt_head",
        defined_in: "chatter-core/src/storage/peer_kt_heads.rs",
        expect: Expect::Wired,
        why: "Decryption queues the head a contact shared for the split-view check.",
    },
    Entry {
        symbol: "gossip::reconcile",
        defined_in: "chatter-core/src/services/signal/kt_anchor/gossip.rs",
        expect: Expect::Wired,
        why: "The KT worker proves a contact's head and this device's pin belong to one log.",
    },
    Entry {
        symbol: "peer_kt_block",
        defined_in: "chatter-core/src/storage/peer_kt_heads.rs",
        expect: Expect::Wired,
        why: "The send trust check refuses a peer whose shared head exposed a split view or whose check the server kept withholding.",
    },
    Entry {
        symbol: "fresh_anonymous_kt_client",
        defined_in: "chatter-core/src/network/grpc/client_pool/anonymous_routes.rs",
        expect: Expect::Wired,
        why: "Contact-head checks run on a fresh unauthenticated connection per batch, never the account channel.",
    },
    Entry {
        symbol: "require_sendable_peer",
        defined_in: "chatter-core/src/crypto/signal/store.rs",
        expect: Expect::Wired,
        why: "SSv2 and sealed plaintext consult the sending trust rule before sealing.",
    },
    // ---- Reactions -------------------------------------------------------
    Entry {
        symbol: "record_reaction",
        defined_in: "chatter-core/src/services/message/mod.rs",
        expect: Expect::Wired,
        why: "It is the only writer of `unified_reactions` and the per-user \
              `current_user_reactions_blob` for DMs and channels. The send path used to \
              call `update_reaction_by_sender`, which bumped the aggregate count only, so \
              `user_has_reacted` always returned false, `toggle_reaction` could never \
              REMOVE, and tapping your own reaction incremented it (observed 1 -> 2 on a \
              Galaxy S9). Lose this caller and un-reacting silently breaks again while \
              every reaction unit test stays green.",
    },
    // ---- Signal: identity change ----------------------------------------
    Entry {
        symbol: "note_identity_change",
        defined_in: "chatter-core/src/services/signal/identity.rs",
        expect: Expect::Wired,
        why: "Parks a peer's identity change in `pending_identity_changes` (v063) from \
              the four send paths in session.rs. Without it the client silently encrypts \
              to a ratchet the peer no longer holds.",
    },
    Entry {
        symbol: "get_pending_identity_change",
        defined_in: "chatter-core/src/storage/key_store.rs",
        expect: Expect::Wired,
        why: "session.rs:172 consults it before every send and refuses a stale session \
              with UntrustedIdentity. Lose this caller and the refusal stops happening.",
    },
    Entry {
        symbol: "accept_peer_identity_change",
        defined_in: "chatter-core/src/services/signal/identity.rs",
        expect: Expect::Wired,
        why: "FIXED — this entry was recorded as DEAD and this test caught it coming \
              alive, which is the outcome it exists for. It is the ONLY code that \
              DELETEs a `pending_identity_changes` row. While unwired, production wrote \
              rows (note_identity_change) and read them (session.rs, returning \
              UntrustedIdentity) but could never clear one, so a peer reinstall wedged \
              that conversation permanently. Now reached from ChatterClient and the \
              in-conversation accept prompt. If this loses its caller again the wedge \
              comes straight back, silently — that is what this entry now guards.",
    },
    Entry {
        symbol: "pending_identity_change",
        defined_in: "chatter-core/src/services/signal/identity.rs",
        expect: Expect::Wired,
        why: "FIXED alongside the entry above. This is the read-back API that SHOWS the \
              user a pending change; while it was unwired the wedge was not merely \
              unfixable but invisible. Now read by the conversation's identity-change \
              prompt. Losing this caller would hide the prompt while still refusing to \
              send — the worst of both states.",
    },
    // ---- Signal: session recovery ---------------------------------------
    Entry {
        symbol: "archive_current_state",
        defined_in: "NONE (libsignal SessionRecord method)",
        expect: Expect::Wired,
        why: "Signal requires session ARCHIVAL, not deletion, on a DecryptionErrorMessage \
              (GRA-607). If the last caller goes, the 1:1 self-heal V47 proves either \
              stops happening or degrades to a hard delete that destroys in-flight \
              messages.",
    },
    Entry {
        symbol: "list_sessions_for_user",
        defined_in: "chatter-core/src/storage/key_store.rs",
        expect: Expect::Wired,
        why: "The enumerator BOTH session-invalidation paths archive through: identity \
              change (crypto/signal/store.rs) and peer device-roster change \
              (InvalidatePeerSessions in services/signal/actor.rs). Its predecessor \
              here was delete_sessions_for_user — a bulk DELETE that destroyed the \
              archived ratchet states in-transit messages decrypt under, the §12 \
              defect. Losing this caller means invalidation stops happening at all: \
              the next send never re-fetches the peer's bundle, and a peer's revoked \
              device keeps a live session.",
    },
    // ---- Blocking: enforced only on the receiving client ------------------
    Entry {
        symbol: "sender_is_blocked",
        defined_in: "chatter-core/src/services/gateway/block_filter.rs",
        expect: Expect::Wired,
        why: "The entire client-side block filter for DMs. Blocking CANNOT be enforced \
              on the server for a sealed send: DeviceMessage.SourceUserID is empty, the \
              prekey-fetch gate is skipped once a session exists, and that RPC serves \
              anonymous callers anyway. So this call — from all three inbound paths in \
              decryption.rs — is the only thing between a blocked sender and the user's \
              inbox. Lose it and blocking silently becomes decorative for every \
              conversation that already has a session, which is the OPEN-ITEMS 7a bug.",
    },
    Entry {
        symbol: "is_blocked",
        defined_in: "chatter-core/src/storage/repositories/user_repo.rs",
        expect: Expect::Wired,
        why: "The durable read the filter stands on. If its caller goes away the filter \
              has to fall back to something, and the something in this codebase is \
              `state/user_state.rs:27 blocked_users` — an in-memory set nothing \
              populates in production, which answers `not blocked` for every \
              server-side block. That set failing open is why `is_profile_user_blocked` \
              already reports false for real blocks.",
    },
    Entry {
        symbol: "blocked_sender_decision",
        defined_in: "chatter-core/src/inbox/polling/device.rs",
        expect: Expect::Wired,
        why: "Both device-inbox arms route the drop through here so it acks. An \
              unacked envelope is re-fetched and re-decrypted on every poll forever, so \
              losing this caller turns a block into a permanent inbox slot for the \
              blocked sender.",
    },
    Entry {
        symbol: "sync_blocked_users",
        defined_in: "chatter-core/src/sync/user_sync.rs",
        expect: Expect::Wired,
        why: "Called by SyncEngine::sync_all. Without it a block only exists on the \
              device that made it: block_user writes the local row and tells the \
              server, and no other device ever asks. The filter reads that table, so \
              losing this caller means blocking on the phone does nothing on the \
              laptop. This replaced UserService::list_blocked_users, which did the same \
              work and had zero production callers.",
    },
    Entry {
        symbol: "needs_signed_prekey_rotation",
        defined_in: "chatter-core/src/crypto/signal/prekey.rs",
        expect: Expect::Wired,
        why: "The gate on the replenisher's 48h signed-prekey rotation \
              (core_services.rs spawn_prekey_replenishment) — the ONLY thing that \
              keeps a live device's signed prekey fresh. The server deliberately \
              serves stale signed prekeys rather than refuse them (refusal is a \
              presence oracle — OPEN-ITEMS §11, f14f877f), so if this check leaves \
              the replenisher, rotation stops on every live device and nothing \
              server-side ever notices: sessions established against the old SPK \
              quietly lose the forward-secrecy contribution rotation exists for. \
              The rotate_signed_prekey symbol itself is unpinnable textually (an \
              actor method shares the name), so the gate is the pin.",
    },
    Entry {
        symbol: "start_background_sync",
        defined_in: "chatter-core/src/services/sync_service.rs",
        expect: Expect::Wired,
        why: "The ONLY production driver of SyncEngine, called from \
              ChatterClient::start. The entry above pins sync_blocked_users's caller \
              (SyncEngine::sync_all) but that check is one hop deep: from 2026-08-03 \
              to 2026-08-06 the whole chain above it was dead — SyncService existed \
              and nothing constructed or started it — so sync_blocked_users was \
              'wired' into an engine that never ran, and cross-device blocks silently \
              did not propagate. This entry pins the top of the chain; between the \
              two, both edges that matter have a tripwire.",
    },
    Entry {
        symbol: "start_channel_message_stream",
        defined_in: "chatter-core/src/services/channel_stream.rs",
        expect: Expect::Wired,
        why: "The ONLY subscriber of server-managed channel messages, called from \
              ChatterClient::start. Before it existed, delivery hung off per-channel \
              subscriptions started from create_channel and join_channel alone, with \
              no re-subscription at login and no reconnect loop — so after any \
              restart a user got zero live messages in every channel joined in a \
              previous session, and opening the channel read local SQLite only \
              (INFRA-1). If this loses its caller, that returns, and nothing else in \
              the client notices.",
    },
    Entry {
        symbol: "solve_async",
        defined_in: "chatter-core/src/crypto/pow.rs",
        expect: Expect::Wired,
        why: "The one proof-of-work solver (server OPEN-ITEMS §130, §133, §134), \
              called from AuthService::register and from \
              auth_service::login_start_paying_pow, which AuthService::login runs \
              for every LoginStart. The server refuses an onion Register without a \
              solution and answers a priced LoginStart with a challenge and no KE2, \
              so if this loses its callers every sign-up over the onion service \
              fails, and any account with three recent failed attempts (anyone's \
              guesses) cannot log in a new device, while clearnet sign-up \
              (difficulty 0) keeps passing every test.",
    },
    Entry {
        symbol: "trusted_device_token_key",
        defined_in: "chatter-core/src/storage/repositories/settings_repo.rs",
        expect: Expect::Wired,
        why: "The trusted-device token's storage key (server OPEN-ITEMS §134), used by \
              AuthService::login to load the token it presents to LoginStart and to \
              store the fresh one LoginFinish returns, and by AuthService::register. \
              Lose the callers and no device ever presents a token: anyone who pays \
              ~20 puzzles a day keeps the owner out of password login on every \
              device, which is exactly the lockout lever tokens exist to remove, and \
              every unit test still passes.",
    },
    // ---- Anonymous groups: removal -------------------------------------
    Entry {
        symbol: "verify_kick_signature_with_key",
        defined_in: "chatter-core/src/services/anon_group/removal.rs",
        expect: Expect::Wired,
        why: "Receive-side kick authentication (services/anon_group/handlers.rs). Lose \
              this caller and any member who knows a group id can remove anyone by \
              sending an unsigned AnonGroupKick.",
    },
    Entry {
        symbol: "kick_member",
        defined_in: "chatter-core/src/services/anon_group/removal.rs",
        expect: Expect::Wired,
        why: "Send-side, signed private-group kick (client/conversation \
              `remove_member`, from Settings › Members › Remove). Dead until \
              2026-10-04: the button sent the group id to the server's channel kick.",
    },
    Entry {
        symbol: "leave_group",
        defined_in: "chatter-core/src/services/anon_group/removal.rs",
        expect: Expect::Wired,
        why: "Private-group leave (client/conversation `leave`, from Settings and \
              the sidebar row menu). Dead until 2026-10-04: a group could not be left.",
    }, // ---- App lock + duress wipe ------------------------------------------
    Entry {
        symbol: "unlock_app",
        defined_in: "chatter-core/src/client/app_lock.rs",
        expect: Expect::Wired,
        why: "The lock screen's only path to core (chatter-ui features/app_lock.rs), and the \
              only caller of full_local_wipe. Lose it and the duress PIN wipes nothing.",
    },
    Entry {
        symbol: "destroy_keys",
        defined_in: "chatter-core/src/storage/local_wipe.rs",
        expect: Expect::Wired,
        why: "First step of the duress wipe (client/app_lock.rs full_local_wipe): the \
              Keystore keys, keyring entry and key files. Lose it and the deleted files' \
              bytes left on flash stay decryptable.",
    },
    Entry {
        symbol: "wipe_rows_and_files",
        defined_in: "chatter-core/src/storage/local_wipe.rs",
        expect: Expect::Wired,
        why: "Second step of the duress wipe: every row, then the data/cache/config dirs.",
    },
    Entry {
        symbol: "set_app_lock",
        defined_in: "chatter-core/src/services/notification_service/mod.rs",
        expect: Expect::Wired,
        why: "Hands the app lock to the notification service (app/core_services.rs). Lose \
              it and notifications show sender and text while the app is locked.",
    },
];

/// Mesh entries. Their callers live in `services/mesh`, which only exists in a
/// `mesh` build, so they are checked only there: `cargo test -p chatter-core
/// --features mesh,testing --test it production_wiring`. Gated, not deleted — a mesh build
/// that loses one of these callers still goes red.
#[cfg(feature = "mesh")]
const MESH_TABLE: &[Entry] = &[
    // ---- Mesh: peer authentication --------------------------------------
    Entry {
        symbol: "evaluate_announce",
        defined_in: "chatter-mesh-link/src/announce.rs",
        expect: Expect::Wired,
        why: "The whole inbound announce trust policy, including the load-bearing check \
              that the sender ID equals SHA256(announced noise key)[..8]. This function \
              HAD zero production callers — mesh peers were unauthenticated on the live \
              path while announce.rs's unit tests passed. It is wired now \
              (services/mesh/ble.rs); this entry stops it regressing.",
    },
    Entry {
        symbol: "verify_packet",
        defined_in: "chatter-mesh-noise/src/sign.rs",
        expect: Expect::Wired,
        why: "The Ed25519 check actually used on the live mesh path. Without it an \
              announce is an unauthenticated stranger claiming a nickname and two keys.",
    },
    Entry {
        symbol: "upsert_verified_announce",
        defined_in: "chatter-mesh-link/src/registry.rs",
        expect: Expect::Wired,
        why: "Records a peer only AFTER verification. bitchat drops an unverified \
              announce outright; recording one would be identity poisoning.",
    },
    Entry {
        symbol: "is_noise_authenticated",
        defined_in: "chatter-mesh-link/src/registry.rs",
        expect: Expect::Wired,
        why: "Gates destructive courier handover on a per-link Noise proof \
              (services/mesh/ble.rs on_announce). It used to be a peer-level \
              has_session check, which a replayed announce rebinding an attacker's \
              link satisfies, handing the victim's carried mail to the attacker.",
    },
    Entry {
        symbol: "needs_rekey",
        defined_in: "chatter-core/src/services/mesh/session.rs",
        expect: Expect::Wired,
        why: "Renegotiates a Noise session at 90% of its nonce budget \
              (services/mesh/ble.rs rekey_if_due). Without a caller the session \
              hard-fails at the limit and DMs to that peer stall.",
    },
    Entry {
        symbol: "seal_prekey",
        defined_in: "chatter-mesh-noise/src/seal.rs",
        expect: Expect::Wired,
        why: "Forward-secret offline mail (services/mesh/prekeys.rs seal_offline, from \
              the BLE courier and relay-drop sealers). Lose it and every courier \
              envelope is sealed to the recipient's long-lived static key, readable \
              by whoever later takes that key.",
    },
    Entry {
        symbol: "open_prekey",
        defined_in: "chatter-mesh-noise/src/seal.rs",
        expect: Expect::Wired,
        why: "Opens mail sealed to our one-time prekeys (services/mesh/prekeys.rs). \
              Without it every peer that holds our bundle sends mail we cannot read.",
    },
    // ---- Mesh: inbound memory -------------------------------------------
    Entry {
        symbol: "reap_stalled",
        defined_in: "chatter-mesh-link/src/backpressure.rs",
        expect: Expect::Wired,
        why: "The only way a partial inbound BLE frame is reclaimed from a peer that \
              stays connected and stops writing: InboundAssembler::append discards a \
              stalled frame only when the same link writes again. Called from the BLE \
              tick (services/mesh/ble.rs reap_stalled_partials). Dead until \
              2026-10-04; without this caller one byte per link pins memory until \
              disconnect.",
    },
];

/// Every entry this build can check.
fn table() -> impl Iterator<Item = &'static Entry> {
    let mesh: &[Entry] = {
        #[cfg(feature = "mesh")]
        {
            MESH_TABLE
        }
        #[cfg(not(feature = "mesh"))]
        {
            &[]
        }
    };
    TABLE.iter().chain(mesh.iter())
}

// ============================================================================
// Source scanning
// ============================================================================

/// Workspace `crates/` directory, derived from this crate's manifest dir.
fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("chatter-core lives under crates/")
        .to_path_buf()
}

fn rust_sources() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(crates_dir()).expect("read crates/") {
        let src = entry.expect("dir entry").path().join("src");
        if src.is_dir() {
            walk(&src, &mut out);
        }
    }
    assert!(
        out.len() > 100,
        "expected to find the workspace sources under {}, found {} files — the path \
         derivation is wrong and this test is asserting nothing",
        crates_dir().display(),
        out.len()
    );
    out
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            walk(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Strip `//` comments, respecting string literals, so a function NAMED in a doc
/// comment is never mistaken for a call to it. Several of these symbols are
/// discussed at length in comments right next to their call sites.
fn strip_comments(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if escaped {
            out.push(c);
            escaped = false;
        } else if c == '\\' {
            out.push(c);
            escaped = true;
        } else if c == '"' {
            in_string = !in_string;
            out.push(c);
        } else if !in_string && c == '/' && bytes.get(i + 1) == Some(&b'/') {
            break;
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

/// Count `{` and net brace depth on a line, ignoring braces inside strings and
/// after a `//`.
fn braces(line: &str) -> (i32, i32) {
    let code = strip_comments(line);
    let mut opens = 0;
    let mut net = 0;
    let mut in_string = false;
    let mut escaped = false;
    for c in code.chars() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            in_string = !in_string;
        } else if !in_string {
            if c == '{' {
                opens += 1;
                net += 1;
            } else if c == '}' {
                net -= 1;
            }
        }
    }
    (opens, net)
}

/// Drop every `#[cfg(test)]` item, brace-matched. Without this the unit tests
/// beside a dead function would count as callers and the whole table would be
/// vacuously green — which is precisely the illusion this file exists to break.
fn strip_cfg_test(src: &str) -> Vec<String> {
    let lines: Vec<&str> = src.lines().collect();
    if lines
        .iter()
        .take_while(|l| {
            let t = l.trim();
            t.is_empty() || t.starts_with("//") || t.starts_with("#![")
        })
        .any(|l| l.trim() == "#![cfg(test)]")
    {
        return Vec::new();
    }
    let mut kept = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        if lines[i].trim_start().starts_with("#[cfg(test)]") {
            let mut j = i + 1;
            let mut depth = 0;
            let mut started = false;
            while j < lines.len() {
                let (opens, net) = braces(lines[j]);
                if opens > 0 {
                    started = true;
                }
                depth += net;
                j += 1;
                if started && depth <= 0 {
                    break;
                }
            }
            i = j;
            continue;
        }
        kept.push(lines[i].to_string());
        i += 1;
    }
    kept
}

/// Is `symbol` CALLED on this line? A definition (`fn symbol`) is not a call, and
/// neither is `use path::symbol;` — a call needs the paren.
fn is_call_site(code: &str, symbol: &str) -> bool {
    if code.contains(&format!("fn {symbol}")) {
        return false;
    }
    let mut rest = code;
    while let Some(pos) = rest.find(symbol) {
        let before_ok = pos == 0
            || !rest[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
        let after = rest[pos + symbol.len()..].trim_start();
        if before_ok && after.starts_with('(') {
            return true;
        }
        rest = &rest[pos + symbol.len()..];
    }
    false
}

/// Production call sites of `symbol`, excluding its defining file.
fn production_callers(symbol: &str, defined_in: &str) -> Vec<String> {
    let mut hits = Vec::new();
    for path in rust_sources() {
        let display = path.to_string_lossy().replace('\\', "/");
        if defined_in != "NONE (libsignal SessionRecord method)" && display.ends_with(defined_in) {
            continue;
        }
        let src = std::fs::read_to_string(&path).expect("read source");
        for (idx, line) in strip_cfg_test(&src).iter().enumerate() {
            let code = strip_comments(line);
            if is_call_site(&code, symbol) {
                hits.push(format!("{display}:{} | {}", idx + 1, line.trim()));
            }
        }
    }
    hits
}

// ============================================================================
// The tests
// ============================================================================

/// A control with no caller is not a control.
///
/// MUTATION: delete the `evaluate_announce(` call at `services/mesh/ble.rs`, or
/// the `kt_anchor::search` call in `services/signal/session/kt.rs`. This test goes
/// red naming the symbol. Nothing else in the suite does — `announce.rs`'s own
/// unit tests and V14/V24/V37 all call those functions directly.
#[test]
fn security_controls_have_at_least_one_production_caller() {
    let mut unwired: Vec<String> = Vec::new();

    for entry in table().filter(|e| e.expect == Expect::Wired) {
        let callers = production_callers(entry.symbol, entry.defined_in);
        if callers.is_empty() {
            unwired.push(format!(
                "\n  {} — ZERO PRODUCTION CALLERS outside {}\n      {}",
                entry.symbol, entry.defined_in, entry.why
            ));
        }
    }

    assert!(
        unwired.is_empty(),
        "A security control lost its last production caller. It still compiles, its own \
         unit tests still pass, and it now does nothing:\n{}\n\nIf the call moved rather \
         than vanished, update `defined_in`. If the control was deliberately retired, \
         delete the entry AND the function — do not leave it reachable-looking.",
        unwired.join("\n")
    );
}

/// The recorded dead wires are still dead — and if one gets fixed, the docs get
/// fixed with it.
///
/// MUTATION: add any production call to `accept_peer_identity_change` outside
/// `services/signal/identity.rs`. This test goes red and tells you to move the
/// entry to `Expect::Wired` and correct the claim in the docs.
#[test]
fn recorded_dead_wires_have_not_silently_come_alive() {
    let mut revived: Vec<String> = Vec::new();

    for entry in table().filter(|e| e.expect == Expect::Dead) {
        let callers = production_callers(entry.symbol, entry.defined_in);
        if !callers.is_empty() {
            revived.push(format!(
                "\n  {} — now has {} production caller(s):\n      {}\n      RECORDED AS: {}",
                entry.symbol,
                callers.len(),
                callers.join("\n      "),
                entry.why
            ));
        }
    }

    assert!(
        revived.is_empty(),
        "A control recorded here as DEAD now has a production caller. That is good news \
         and a required doc change, not a test to silence:\n{}\n\n  1. Flip the entry to \
         `Expect::Wired` so the new caller can never silently vanish.\n  2. Correct the \
         claim in VALIDATED.md / CLAUDE.md that says this path is unreachable.",
        revived.join("\n")
    );
}

/// Every production consumer of a sealed-sender decrypt must refuse
/// `CiphertextMessageType::Plaintext`.
///
/// `SealedSenderManager::decrypt` returns Plaintext contents VERBATIM — those
/// bytes never entered `message_decrypt_*`. The carve-out exists only for the
/// DecryptionErrorMessage ride-along. It leaked to three other paths
/// (`gateway/decryption.rs` process_dm_message, `services/pairwise.rs`,
/// `inbox/processor.rs`) and stayed leaked until someone read all four by hand.
///
/// A file-level check is coarse on purpose: every one of those three files had
/// NO mention of `Plaintext` anywhere, so this would have caught all three. The
/// expected-set assertion is the other half — a NEW consumer file must justify
/// itself rather than inherit the carve-out by default.
///
/// MUTATION: delete the `CiphertextMessageType::Plaintext` refusals from
/// `services/gateway/decryption.rs`. This test goes red; no other test in the crate
/// notices, because the only existing coverage
/// (`sealed_sender_decrypt_labels_unratcheted_plaintext`) asserts the LABEL is
/// produced, never that a caller acts on it.
#[test]
fn every_sealed_sender_decrypt_consumer_refuses_unratcheted_plaintext() {
    /// Files that consume a sealed-sender decrypt and are known to refuse
    /// Plaintext. A new entry here is a deliberate security review, not a typo
    /// fix.
    const EXPECTED_CONSUMERS: &[&str] = &[
        // Identified/group gateway: only the 0xC0 DecryptionErrorMessage
        // ride-along is accepted as Plaintext; anything else is refused.
        "chatter-core/src/services/gateway/decryption/mod.rs",
        // Mailbox DM path: refuses every Plaintext before Content::decode.
        "chatter-core/src/services/gateway/decryption/dm.rs",
        // Durable receive: `decrypt_durable_inner` returns None for Plaintext
        // before reading the bytes, surfaced as PlaintextRejected.
        "chatter-core/src/crypto/signal/receive_store.rs",
        // Plumbing: forwards the (result, type) tuple to the consumers above and
        // never interprets the bytes itself.
        "chatter-core/src/services/signal/actor/runtime.rs",
        // The primitive's own unit tests (a `#[cfg(test)] mod tests;` file, which
        // strip_cfg_test cannot see as test code from inside the file).
        "chatter-core/src/crypto/signal/sealed_sender/tests.rs",
    ];

    let mut consumers: BTreeMap<String, bool> = BTreeMap::new();

    for path in rust_sources() {
        let display = path.to_string_lossy().replace('\\', "/");
        let src = std::fs::read_to_string(&path).expect("read source");
        let kept = strip_cfg_test(&src);
        let code: Vec<String> = kept.iter().map(|l| strip_comments(l)).collect();

        let decrypts = code.iter().any(|l| {
            is_call_site(l, "decrypt_message") || l.contains("SealedSenderManager::decrypt(")
        });
        if !decrypts {
            continue;
        }
        // The primitive itself is where the carve-out is DEFINED; it labels
        // rather than refuses.
        if display.ends_with("chatter-core/src/crypto/signal/sealed_sender.rs") {
            continue;
        }
        let refuses = code
            .iter()
            .any(|l| l.contains("CiphertextMessageType::Plaintext"));
        consumers.insert(display, refuses);
    }

    let unguarded: Vec<&String> = consumers
        .iter()
        .filter(|(_, refuses)| !**refuses)
        .map(|(f, _)| f)
        .collect();
    assert!(
        unguarded.is_empty(),
        "These files decrypt a sealed-sender message but never mention \
         `CiphertextMessageType::Plaintext`, so unratcheted attacker-chosen bytes reach \
         them looking exactly like ratchet-authenticated plaintext:\n  {}\n\nRefuse the \
         type (see `unratcheted_plaintext_rejected`) unless the file is the \
         DecryptionErrorMessage handler.",
        unguarded
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );

    let found: Vec<String> = consumers.keys().cloned().collect();
    let unexpected: Vec<&String> = found
        .iter()
        .filter(|f| !EXPECTED_CONSUMERS.iter().any(|e| f.ends_with(e)))
        .collect();
    assert!(
        unexpected.is_empty(),
        "A NEW sealed-sender decrypt consumer appeared:\n  {}\n\nIt mentions Plaintext, \
         so it probably refuses it — confirm that it does, then add it to \
         EXPECTED_CONSUMERS. This assertion exists because the last time a consumer was \
         added, the Plaintext carve-out was inherited by accident on three paths.",
        unexpected
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );

    for expected in EXPECTED_CONSUMERS {
        assert!(
            found.iter().any(|f| f.ends_with(expected)),
            "{expected} no longer calls a sealed-sender decrypt. If the path was removed \
             that is fine — drop it from EXPECTED_CONSUMERS. If it was refactored, make \
             sure the refusal moved with it."
        );
    }
}

/// Production body of `fn name` in `lines` (already `#[cfg(test)]`-stripped),
/// comments removed, brace-matched from the signature.
fn fn_body(lines: &[String], name: &str) -> Option<String> {
    let start = lines.iter().position(|l| {
        let code = strip_comments(l);
        code.contains(&format!("fn {name}(")) || code.contains(&format!("fn {name}<"))
    })?;
    let mut body = String::new();
    let mut depth = 0;
    let mut started = false;
    for line in &lines[start..] {
        let (opens, net) = braces(line);
        if opens > 0 {
            started = true;
        }
        depth += net;
        body.push_str(&strip_comments(line));
        body.push('\n');
        if started && depth <= 0 {
            return Some(body);
        }
    }
    None
}

/// The background verifier keeps anonymous inclusion and consistency lookups
/// on the Tor client and anchors the result before returning a trust verdict.
#[test]
fn anonymous_peer_verification_is_anchored_to_the_device_pin() {
    const SESSION: &str = "chatter-core/src/services/signal/session/";
    const CHAIN: &[(&str, &str)] = &[
        ("run_peer_verifier", "verify_peer_key"),
        ("verify_peer_key", "job_client"),
        ("job_client", "secret_kt_client"),
        ("verify_peer_key", "lookup_identity"),
        ("lookup_identity", "kt_anchor::search"),
    ];

    let files: Vec<_> = rust_sources()
        .into_iter()
        .filter(|p| p.to_string_lossy().replace('\\', "/").contains(SESSION))
        .collect();
    assert!(
        !files.is_empty(),
        "no files under {SESSION} — update SESSION"
    );
    let lines: Vec<String> = files
        .iter()
        .flat_map(|p| strip_cfg_test(&std::fs::read_to_string(p).expect("read session module")))
        .collect();

    let mut broken = Vec::new();
    for (caller, callee) in CHAIN {
        match fn_body(&lines, caller) {
            None => broken.push(format!("\n  fn {caller} not found in {SESSION}")),
            Some(body) if !body.lines().any(|l| is_call_site(l, callee)) => {
                broken.push(format!("\n  {caller} no longer calls {callee}"))
            }
            Some(_) => {}
        }
    }

    assert!(
        broken.is_empty(),
        "The background peer verifier no longer proves anonymous lookups on the device's pinned log.{}",
        broken.join("")
    );
}

#[test]
fn delivery_paths_do_not_call_key_transparency_network_methods() {
    const DELIVERY_MODULES: &[&str] = &[
        "/services/message/",
        "/services/anon_dm/",
        "/services/anon_group/",
        "/services/pairwise.rs",
        "/services/gateway/",
        "/services/user/friends.rs",
        "/services/signal/session/encrypt.rs",
        "/services/signal/session/establish.rs",
        "/services/signal/session/devices.rs",
        "/inbox/",
        "/client/outgoing.rs",
    ];
    const NETWORK_METHODS: &[&str] = &[
        "verify_peer_key",
        "kt_anchor::search",
        "gossip::reconcile",
        "get_proof",
        "get_key_transparency_proof",
        "get_consistency_proof",
    ];
    for path in rust_sources() {
        let filename = path.to_string_lossy().replace('\\', "/");
        if !DELIVERY_MODULES
            .iter()
            .any(|entry| filename.contains(entry))
        {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("read delivery module");
        for method in NETWORK_METHODS {
            assert!(
                !strip_cfg_test(&source)
                    .iter()
                    .any(|line| is_call_site(line, method)),
                "{filename} calls the KT network method {method}"
            );
        }
    }
}

/// The scanner itself must be able to fail.
///
/// A source-grep test that silently matches nothing is worse than no test: it is
/// a green light wired to nothing. This is the V0 detector self-check applied to
/// this file — prove the machinery finds a caller that IS there, and does not
/// invent one that is not.
#[test]
fn scanner_self_check() {
    let real = production_callers(
        "sender_is_blocked",
        "chatter-core/src/services/gateway/block_filter.rs",
    );
    assert!(
        !real.is_empty(),
        "positive control failed: sender_is_blocked IS called from \
         services/gateway/decryption.rs, so a scanner that reports zero here is broken, \
         and every Dead verdict in this file is meaningless"
    );

    let fictional = production_callers("no_such_function_exists_anywhere", "NONE");
    assert!(
        fictional.is_empty(),
        "negative control failed: the scanner matched a function that does not exist"
    );

    // A call that appears ONLY inside `#[cfg(test)]` must not count, or every
    // dead function with unit tests would read as wired.
    let src = "\
fn f() { real_call(); }
#[cfg(test)]
mod tests {
    #[test]
    fn t() { test_only_call(); }
}
";
    let kept = strip_cfg_test(src).join("\n");
    assert!(kept.contains("real_call"), "stripper ate production code");
    assert!(
        !kept.contains("test_only_call"),
        "stripper left a #[cfg(test)] call in place — dead functions with unit tests \
         would then read as wired, which is the exact illusion this file exists to break"
    );

    // A name in a comment is not a call.
    assert!(
        !is_call_site(
            &strip_comments("// see evaluate_announce() for the policy"),
            "evaluate_announce"
        ),
        "a function named in a comment counted as a caller"
    );
    assert!(
        !is_call_site("fn evaluate_announce(", "evaluate_announce"),
        "the definition counted as a call to itself"
    );
    assert!(
        is_call_site("let x = evaluate_announce(a, b);", "evaluate_announce"),
        "a real call was missed"
    );
}
