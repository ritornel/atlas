# Trust chain and wire envelope

How an atlas is laid out, how a reader knows that what it reads is what was built, and what a hostile file cannot do to it. [`schema.md`](schema.md) has the namespaces, the records and the limits on them.

**What exists.** The compiler writes, and `atlas-reader` verifies, everything a local `file://` archive needs: the layout (section 3.1), the shard envelope with its proofs and the blobs (section 5), bounded decoding (section 6) and the rules for local files (section 7). The signed control plane (section 4) and serving over HTTPS (section 3.2) are specified, and `atlas-format` checks signed documents, but no root key has been made and nothing is published yet.

"Hub" is a Ritornel server that reads the atlas.

---

## 1. Decisions

- **Offline root-signed pointer with inline BLAKE3 Merkle proofs.** There is no online build-key tier in v1. The monthly build host holds zero signing keys. After reviewing a human-readable build diff and corpus-cap census, the operator signs a ~1 KB `latest.json` offline using the root quorum. Shards authenticate against per-namespace BLAKE3 Merkle roots in the hash-pinned `manifest.json` via inline sibling proofs. This removes delegated build keys, key validity windows, revocation propagation windows, and per-shard Ed25519 signatures in one move.
- **Zstd over sorted length-prefixed `(key, json)` shards, with one compact binary index.** Every data namespace except `id/dur_ds/` stores UTF-8 JSON objects decoded by `serde_json`, without a custom record decoder.
- **`file://` local archive first, public HTTPS second.** A local archive needs zero signing keys, and a reader verifies all inline BLAKE3 Merkle proofs and blob digests against a local `manifest.json`. Turning on public HTTPS later adds only `/v1/root.json` and offline-signed `/v1/latest.json` without changing a single shard or manifest byte.
- **Origin-only mutable control plane; mirrors serve immutable bytes only.** Hubs fetch `/v1/root.json`, `/v1/root/{v}.json`, and `/v1/latest.json` only from the canonical origin. Community mirrors and CDNs serve immutable manifests, shards, and content-addressed blobs.
- **Separate monotonic pointer sequence from content generation.** `latest.json` advances a monotonic `pointer_seq` that points to a content `generation_id` and `manifest_blake3`. Rolling back a bad generation flips one ~1 KB file instead of re-signing and re-uploading the whole generation.

---

## 2. Goals, Non-Goals, and Threat Model

### 2.1 Goals and Non-Goals

- **End-to-end authenticity over untrusted storage and transport:** Every shard, dictionary, vocabulary, and overflow blob is checked against the manifest before decompression or parsing, and every manifest against a signed pointer. The outer envelope of a signed document is parsed first, within strict bounds. So is a new root, since it has the keys to check it with, but it is accepted only once the quorums of the old and the new keys hold. The payload of a pointer is parsed after its signatures hold. A local archive has no signatures: checking it shows that it is consistent with its manifest, and it is authentic only as far as the digest of that manifest is known from elsewhere.
- **Bounded decoding:** Malformed or hostile archive inputs cannot cause unbounded memory allocation, zstd window bombs, trailing-frame smuggling, path traversal, or panics in the program that reads them. Every crate here compiles with `#![forbid(unsafe_code)]`; that lint covers their Rust code only, and not the C inside `zstd-sys`.
- **Honest about privacy:** A shard has the records of many entities, which obscures a single isolated lookup but does **not** provide library-level k-anonymity over HTTPS: intersecting fetched shard IDs across independently hashed namespaces from one IP address can give away the single albums that are looked up. Whoever wants zero exposure reads a local `file://` snapshot.
- **Not a live database or artwork mirror:** Brand-new releases, albums absent from the snapshot and pictures have to come from elsewhere. The atlas carries verified pointers to pictures on Wikimedia Commons, never pixels.

### 2.2 Threat Model

| Actor / Surface | Trust Level | Assumed Capabilities | Impact if Unmitigated | Mitigations |
|---|---|---|---|---|
| Offline root key quorum (`m-of-n` Ed25519) | Trusted | Compromise of `< m` keys tolerated; compromise of `>= m` keys is out of scope. | Full forgery of `latest.json` and root rotations. | Air-gapped / hardware key storage; compiled-in pinned root checkpoint; chained dual-quorum root rotation. |
| Monthly build VM (pre-signing) | Semi-trusted (holds zero keys) | Can tamper with compiled shards, inject unexpected URLs, or craft hostile compressed payloads before the operator signs. | Poisoned metadata or resource exhaustion on hubs after signing. | Build VM has no signing key; operator reviews reproducible diff summary (entity counts, churn %, top deltas, corpus-cap census gate) before signing `latest.json`; client enforces parser bounds, `window_log_max`, and compiled-in URL/host allowlists. |
| Upstream editors / vandalism (MusicBrainz, Discogs, Wikidata) | Untrusted | Anyone can edit upstream entities; monthly snapshots freeze vandalism for 30–45 days while live APIs heal in hours. | Malicious URLs, SSRF/tracking pixel injection, markup/XSS injection, or bad credits frozen for a month. | Hub fetches remote images/assets only from compiled-in hosts using validated path components; outbound display URLs require `https://` and per-type host allowlists; all atlas text renders strictly as plain text with zero HTML, Markdown, or BBCode interpretation; what a person decided in their library always outranks atlas facts. |
| Origin object store, CDN, community mirrors, MitM / ISP | Untrusted | Arbitrary byte modification, cross-shard/namespace/generation swapping, rollback to old generations, freeze on stale data, selective HTTP 404 withholding, compression bombs. | Corrupted library metadata, silent missing matches, rollback to buggy snapshots, or memory exhaustion. | Origin-only mutable control plane; offline-signed `latest.json`; inline BLAKE3 Merkle proofs binding `(ns_id, shard_id, flags, dict_id, uncompressed_len, payload)` verified before decompression; monotonic `(root_version, pointer_seq)` high-water mark; complete-shard existence invariant; bounded single-frame `zstd`; `Accept-Encoding: identity`; zero HTTP redirects. |
| Malformed local or remote archive input | Untrusted | Crafted zstd frames (large window, multi-frame, skippable), duplicate JSON keys, oversized overflow chains, symlinks/FIFOs/UNC paths in `file://` archives. | OOM crash, parser divergence between verifier and reader, path escape, or blocking read on FIFO. | Single-frame `zstd` gate with per-class `window_log_max` and `.take(cap + 1)`; mandatory duplicate-key rejection on control/manifest JSON; compiled-in `ns_id -> ns_path` table; nonblocking regular-file-only `O_RDONLY \| O_NOFOLLOW \| O_NONBLOCK` reads and Windows UNC/reparse-point refusal in `file://` mode. |
| CDN / mirror traffic observer | Untrusted | Observes fetched shard IDs across `id/*`, `albums`, and `people` per IP address. | Can tell the albums in a library by the shards that are fetched together. | Documented honestly (never claim k-anonymity); a hub asks before it fetches; local `file://` snapshot for private operation without any traffic. |
| Hub system clock | Untrusted (soft clock) | Headless hardware may boot at 1970 without NTP or drift forward. | Boot-time future-date rejection deadlock, false staleness notices, or premature expiry rejection. | Explicit `clock_synced` check against `max(binary_build_time, verified_published_at_floor)`; skip future-date and expiry checks while unsynced while keeping quorum and `pointer_seq` enforcement; never trust HTTP `Date:`; no `not_before` checks; soft staleness on `latest.json` expiry. |

---

## 3. URL Layout, Caching, and Operational Resilience

### 3.1 Canonical Path Layout

All HTTPS endpoints live under `/v1/` on the canonical origin (control plane + data) or on a mirror (immutable data only):

```text
# Mutable control plane (origin-only over HTTPS)
/v1/root.json                          # Byte-identical copy of highest /v1/root/{v}.json (SignedJson)
/v1/root/{v}.json                      # Immutable root chain step v = 1, 2, ... (SignedJson)
/v1/latest.json                        # Offline root-signed pointer to active generation (SignedJson)

# Immutable generation and content-addressed data (origin, CDN, mirrors, or local file://)
/v1/{gen}/manifest.json                # Unsigned UTF-8 JSON authenticated by latest.manifest_blake3
/v1/{gen}/{ns_path}/{sid:05x}.bin      # RMA1 shard with inline BLAKE3 Merkle proof (fixed 5 lowercase hex digits)
/v1/blobs/{blake3_hex}.zst             # Bare zstd blob (dict, vocab, overflow, future filter); no RMA1 header
```

Rules:
- `{gen}` matches `^[0-9]{4}-[0-9]{2}(-[1-9][0-9]*)?$` (for example `2026-12` or emergency rebuild `2026-12-2`).
- `{ns_path}` is **never read from `manifest.json`**. The client maps `ns_id: u16` to `{ns_path}` through a compiled-in registry table (defined in [`schema.md`](schema.md)). This eliminates manifest-driven path traversal in both HTTPS and `file://` modes.
- `{sid:05x}` is always zero-padded to **5 lowercase hex digits** (`00000`..`fffff`, matching `depth <= 20` and up to `1,048,576` shards; v1 Layer 1 uses up to `1ffff` at `depth = 17`), regardless of `n_shards`. There is no `hex_width` field in the manifest.
- `{blake3_hex}` is always 64 lowercase ASCII hex digits (`^[0-9a-f]{64}$`).

### 3.2 HTTP, CDN, and Retention Rules

1. **No transparent proxy compression:** Every `.bin` and `.zst` object MUST be served with:
   - `Content-Type: application/octet-stream`
   - `X-Content-Type-Options: nosniff`
   - **No `Content-Encoding` header** (compression is application-level `zstd` inside verified bytes).
   - `Cache-Control: public, max-age=31536000, immutable`
2. **Control-file headers and CDN Browser TTL:**
   - `/v1/root.json` and `/v1/latest.json`: `Content-Type: application/json`, `Cache-Control: public, max-age=300, must-revalidate`.
   - `/v1/root/{v}.json` and `/v1/{gen}/manifest.json`: `Content-Type: application/json`, `Cache-Control: public, max-age=31536000, immutable`.
   - **CDN Browser TTL MUST respect origin headers:** Configure the CDN Cache Rule (or zone setting) to **Browser TTL = Respect origin TTL**. A CDN that sets a browser TTL of its own rewrites `max-age=300` on `/v1/latest.json` and delays 1-file rollbacks from 5 minutes to hours.
   - **Conditional polling (`If-None-Match`):** Hubs SHOULD persist `ETag` and send `If-None-Match` when polling `/v1/latest.json` and `/v1/root.json`; edge cache serves `304 Not Modified` (`HIT`, `0` body bytes) when unchanged.
3. **Client HTTP discipline:**
   - TLS 1.2+ (`rustls`) on `https://`; loopback plain `http://` permitted only in tests.
   - Send `Accept-Encoding: identity` and **reject** any response carrying a `Content-Encoding` header other than absent or `identity`.
   - Follow **zero HTTP redirects**.
   - Send `User-Agent: Ritornel/<version> ( https://ritornel.app )`.
   - Enforce per-class compressed byte caps while streaming chunks (`bytes.len() + chunk.len() > cap`), never trusting `Content-Length`.
   - Per-request timeout: `30 s`. Client concurrency pacing: `16`–`32` concurrent HTTP/2 streams on one pooled connection.
4. **CDN abuse controls without self-DoS:**
   - Configure edge Cache Rules to **ignore query strings** and edge-cache `404` responses (`max-age=300`) so `?rand=...` cannot bypass edge cache and amplify origin reads.
   - **Do not apply a 500–1,000 req/min/IP WAF burst cap.** A cold start can ask for several shards per album in quick succession, and a low per-IP burst cap would block legitimate hubs. Rely on client concurrency pacing, edge caching, high-ceiling origin anomaly alerts, and a published bulk `.tar` / WebSeed snapshot for archivists.
5. **Count-based retention (never blind age-based lifecycle deletion):**
   - Publish sequence: (a) upload new `/v1/blobs/*`, `/v1/{gen}/{ns_path}/*`, and `/v1/{gen}/manifest.json`; (b) verify publish gates and human diff summary; (c) offline-sign and upload `/v1/latest.json`; (d) **after** confirming the new `latest.json` serves cleanly, the publish script prunes older generations by count, keeping **current + 2 prior** (3 live generations).
   - Never attach an age-based bucket lifecycle rule (such as 60-day object expiration) to `/v1/` prefixes: if a monthly build slips past 60 days, an age rule deletes the live generation and breaks every hub with HTTP 404.
   - **Transitive blob garbage collection:** Content-addressed blobs under `/v1/blobs/` MUST be garbage-collected using the **full transitive reference closure** across all retained generations (`current + 2 prior`, plus any active rollback target): the union of (a) every direct `/v1/blobs/{blake3_hex}.zst` hash listed in each retained `manifest.json` (`dict`, `blobs`, `changed_in_gen`) and (b) every overflow stub hash (`b` and all `p[]` entries) extracted from every shard in those retained generations (the compiler writes them to `gen_blobs.txt` — never manifest-only). Never delete a blob referenced by any retained generation.
6. **Layer-1-only mirrors and complete-shard existence:**
   - The compiler emits every shard `0 .. n_shards - 1` of every included namespace (even if `0` records) so an HTTP `404` on any in-range shard of a layer the mirror serves is unambiguously a mirror fault or withholding attack, never a "not found" answer.
   - A mirror configuration declares which layers it serves (default: Layer 1 only). Hubs never query a Layer-1-only mirror for Layer 2 or Layer 3 namespaces, so a Layer-1 mirror's `404` on `layer2/*` does not trigger a fault.

---

## 4. Cryptographic Trust Chain

### 4.1 Primitives and Key IDs

- **Signatures:** RFC 8032 PureEd25519 verified strictly via `ed25519_dalek::VerifyingKey::verify_strict()` (rejects small-order points and non-canonical `S`).
- **Hash:** BLAKE3 (256-bit digest).
- **Key ID:** `key_id: [u8; 8] = blake3(b"ritornel-atlas-v1-keyid\0" || pubkey_32)[0..8]`, encoded in JSON as 16 lowercase hex characters. Clients always recompute `key_id` from `pubkey_b64` and reject any key entry whose declared `key_id` does not match, as well as duplicate public keys or duplicate `key_id`s.

### 4.2 Atomic `SignedJson` Envelope

`/v1/root.json`, `/v1/root/{v}.json`, and `/v1/latest.json` use one uniform outer JSON wrapper so signatures cover the exact UTF-8 payload bytes without JSON canonicalization ambiguity or detached-signature cache skew:

```json
{
  "payload_b64": "eyJwb2ludGVyX3NlcSI6NDIsImdlbmVyYXRpb25faWQiOiIyMDI2LTEyIiwi...",
  "signatures": [
    {
      "key_id": "a1b2c3d4e5f60718",
      "sig_b64": "6mQ8...base64-encoded-64-bytes..."
    }
  ]
}
```

Verification rules, in this order but for the payload of a root (rule 6):
1. Enforce control-file byte cap (`<= 64 KiB`), strict UTF-8, JSON nesting depth `<= 32`, **mandatory duplicate-JSON-key rejection** via a custom `serde_json` `MapAccess` visitor (default `serde_json` silently keeps the last duplicate key), and `deny_unknown_fields` on the outer envelope.
2. Enforce signature-array bounds: require `1 <= signatures.len() <= 32` on root envelopes (`/v1/root.json`, `/v1/root/{v}.json`, supporting disjoint 16-of-16 to 16-of-16 rotations) and `1 <= signatures.len() <= 16` on `/v1/latest.json`. Reject duplicate `key_id` entries in `signatures`.
3. Decode `payload_b64` and each `sig_b64` using strict non-malleable standard Base64 (canonical padding, non-zero trailing bits rejected); each signature MUST decode to exactly 64 bytes.
4. Construct the signing digest using the **compiled-in domain constant for the requested endpoint** (there is no untrusted outer `domain` or `schema` field):
   - Root documents (`/v1/root.json`, `/v1/root/{v}.json`): `digest = blake3(b"ritornel-atlas-v1-root\0" || payload_bytes)`
   - Pointer document (`/v1/latest.json`): `digest = blake3(b"ritornel-atlas-v1-latest\0" || payload_bytes)`
5. Verify Ed25519 signatures over the 32-byte `digest` against the authorized root public keys, counting **distinct verified public keys** (not merely distinct `key_id`s). Ignore unknown `key_id`s during multi-key quorum checks unless fewer than `threshold` valid signatures remain.
6. Parse `payload_bytes` as UTF-8 JSON, for a pointer only after its signatures hold, and for a candidate root before that, to have its keys, but without accepting anything from it until both quorums hold. Parse with **mandatory duplicate-key rejection**, `deny_unknown_fields`, and strict integer type validation (reject floats, negatives where unsigned, and out-of-range integers).

### 4.3 Unified Root Document and Chained Rotation

There is a single versioned root document `/v1/root/{v}.json` (`v = 1, 2, ...`), immutable once published. `/v1/root.json` is a byte-identical copy of the highest version. A hub ships with a complete compiled-in trusted root bootstrap checkpoint initialized at `v = 1`:

```text
(pinned_root_version, pinned_root_blake3, pinned_root_bytes, pinned_threshold, pinned_keys, pinned_min_pointer_seq)
```

Here `pinned_root_bytes` is the canonical verified root JSON payload bytes for `v = 1`, and `pinned_root_blake3 = blake3(pinned_root_bytes)`. On a fresh install `AtlasCursor`, the state that a hub keeps between runs, initializes its persisted root state directly from this checkpoint tuple, so `persisted_root_blake3` and `persisted_root_bytes` are always present and never missing.

Root payload schema:

```json
{
  "root_version": 1,
  "root_threshold": 2,
  "root_keys": [
    { "key_id": "a1b2c3d4e5f60718", "pubkey_b64": "<strict base64 32B>" },
    { "key_id": "9f8e7d6c5b4a3928", "pubkey_b64": "<strict base64 32B>" },
    { "key_id": "1029384756afbced", "pubkey_b64": "<strict base64 32B>" }
  ],
  "published_at_unix": 1796083200,
  "expires_at_unix": 1827619200,
  "min_pointer_seq": 1
}
```

Invariants and rotation walk:
- `1 <= root_threshold <= root_keys.len() <= 16` (2-of-3 offline hardware/air-gapped keys recommended; 1-of-N single-operator hardware ceremony is permitted when `root_threshold == 1`).
- `published_at_unix` and `expires_at_unix` are integer Unix seconds (`i64`); `expires_at_unix > published_at_unix` (recommended root lifetime: `365–400 days`, refreshed via offline root ceremony before expiry).
- **Discovering and verifying a root update:**
  1. Fetch `/v1/root.json` from the canonical origin (`<= 64 KiB`).
  2. Perform a bounded, untrusted pre-read of **only** the integer `root_version` on `/v1/root.json` purely as a discovery hint (`hint_version`), then discard the unverified hint object immediately after extracting the integer. Reject `hint_version < persisted_root_version` and reject `hint_version - persisted_root_version > MAX_ROOT_CHAIN_STEPS` (`32` steps per sync).
  3. If `hint_version == persisted_root_version` (including fresh installs where `persisted_root_version == pinned_root_version`), verify `/v1/root.json` against `persisted_keys` (`>= persisted_threshold`), decode `fetched_root_payload_bytes`, require `blake3(fetched_root_payload_bytes) == persisted_root_blake3` (and exact equality with `persisted_root_bytes`, rejecting equivocation at the same version), and evaluate root expiry per Section 4.5.
  4. If `hint_version > persisted_root_version`, walk step by step for each `v` in `(persisted_root_version + 1) ..= min(hint_version, persisted_root_version + 32)`:
     - Fetch `/v1/root/{v}.json` from the canonical origin (`<= 64 KiB`).
     - Validate `1 <= signatures.len() <= 32`, decode `cand_payload_bytes`, and validate the candidate `root_keys` and `root_threshold` (recomputing every `key_id`, rejecting duplicate pubkeys or duplicate `key_id`s).
     - Verify `>= prev.root_threshold` distinct signatures from `prev.root_keys` **AND** `>= cand.root_threshold` distinct signatures from `cand.root_keys` over `blake3(b"ritornel-atlas-v1-root\0" || cand_payload_bytes)`.
     - Require `cand.root_version == v` and `cand.min_pointer_seq >= prev.min_pointer_seq`. Ignore `prev.expires_at_unix` during intermediate catch-up steps.
     - Compute `cand_root_blake3 = blake3(cand_payload_bytes)` and **persist verified root state atomically in `AtlasCursor` on every verified rotation step** as `(root_version, root_blake3, root_payload_bytes, threshold, keys, min_pointer_seq, expires_at_unix)` independently of pointer or manifest activation. A subsequent failure on `latest.json` or a crash never rolls back a verified root rotation or its raised `min_pointer_seq` floor.
  5. Verify `/v1/root.json` against the active verified root quorum and require `blake3(root_json_payload_bytes) == persisted_root_blake3` (and byte-identical envelope/payload consistency with `/v1/root/{hint_version}.json`). When `clock_synced == true` (Section 4.5), require `wall_clock_unix <= final_root.expires_at_unix` (root expiry is a hard stop for online sync).

### 4.4 Pointer Document (`latest.json`), Anti-Rollback, Atomic Acceptance, and One-File Rollback

`latest.json` payload schema:

```json
{
  "pointer_seq": 42,
  "generation_id": "2026-12",
  "manifest_blake3": "9c3f8a...64-lowercase-hex-chars...",
  "published_at_unix": 1796083200,
  "expires_at_unix": 1799971200,
  "min_client_schema": 1
}
```

Verification and atomic acceptance rules:
1. Verify `latest.json` (`1 <= signatures.len() <= 16`) against the active verified root quorum (`>= root_threshold` distinct signatures over `blake3(b"ritornel-atlas-v1-latest\0" || payload_bytes)`).
2. Validate `generation_id` matches `^[0-9]{4}-[0-9]{2}(-[1-9][0-9]*)?$`, `manifest_blake3` is 64 lowercase hex chars, and `0 < expires_at_unix - published_at_unix <= 45 * 86400`. When `clock_synced == true` (Section 4.5), enforce `published_at_unix <= wall_clock_unix + 86400`; when `clock_synced == false`, skip this future-date check.
3. Check `min_client_schema <= CLIENT_MAX_SCHEMA` (`1`). If unsupported, surface an upgrade note and **do not advance** `AtlasCursor`.
4. Anti-rollback and anti-equivocation against persisted pointer state and the root's `min_pointer_seq` floor:
   - Require `latest.pointer_seq >= max(high_water_pointer_seq, root.min_pointer_seq)`. Reject any lower `pointer_seq`.
   - **Equal `pointer_seq`:** If a pointer has already been accepted at `latest.pointer_seq == high_water_pointer_seq`, require `latest.manifest_blake3 == persisted_manifest_blake3` (and `latest.generation_id == persisted_generation_id`). An identical pointer is an idempotent no-op; a different `manifest_blake3` at the same `pointer_seq` is rejected as an equivocation error and does not advance state.
5. Fetch `/v1/{latest.generation_id}/manifest.json` (`<= 256 KiB`) from origin or mirror, verify `blake3(manifest_bytes) == latest.manifest_blake3`, parse with mandatory duplicate-key rejection, and verify `manifest.generation_id == latest.generation_id`, `manifest.schema_version == 1`, and namespace compatibility (Section 5.1).
6. **Atomic pointer-acceptance transaction:** Only after steps 1–5 all succeed, commit a **single transaction** on `AtlasCursor` that atomically advances `(pointer_seq, generation_id, manifest_blake3, verified_published_at_floor)` (where `verified_published_at_floor = max(persisted_verified_published_at_floor, latest.published_at_unix)`). Root state persistence (Section 4.3) and pointer acceptance are intentionally separate transactions so root rotations survive manifest failures while pointer state never advances to an unverified manifest.
7. **Concurrent refresh serialization:** A hub holds a single active sync writer/lease around root-walk and pointer-acceptance refreshes so two concurrent refreshes, such as a lookup during a background run, cannot race or regress `AtlasCursor`.
8. **One-file rollback:** To roll back bad generation `2026-12` (`pointer_seq = 42`) to prior retained generation `2026-11`, the operator signs a single new `latest.json` with `pointer_seq = 43`, `generation_id = "2026-11"`, and `2026-11`'s existing `manifest_blake3`. Zero shards or blobs are re-signed or re-uploaded.

### 4.5 Unsynchronized-Clock Boot Handling and Soft Staleness

Headless hubs can boot at `1970-01-01` without NTP before network time syncs. Never trust HTTP `Date:` headers, and enforce no `not_before` checks. Define:

```text
clock_floor = max(BINARY_BUILD_TIMESTAMP_UNIX, verified_published_at_floor)
clock_synced = (wall_clock_unix >= clock_floor)
```

- **When `clock_synced == true`:**
  - Enforce `latest.published_at_unix <= wall_clock_unix + 86400`.
  - Evaluate soft staleness against `wall_clock_unix` (`wall_clock_unix > latest.expires_at_unix`).
  - Evaluate root expiry against `wall_clock_unix` (`wall_clock_unix > root.expires_at_unix`).
- **When `clock_synced == false`:**
  - **Skip** the `published_at_unix > wall_clock_unix + 86400` future-date rejection so a hub booting at 1970 (or behind a newly published snapshot) does not deadlock against a newer signed pointer; rely on offline root quorum signatures and `pointer_seq` monotonicity.
  - Surface a plain status note (`"system clock not synchronized"`).
  - Do **not** treat the root document or pointer as expired based on `wall_clock_unix`.
  - Continue advancing `verified_published_at_floor` strictly monotonically (`max(verified_published_at_floor, latest.published_at_unix)`) from verified signed pointers.
  - Automatically re-run freshness and root-expiry checks once `wall_clock_unix` advances past `clock_floor` (`clock_synced` transitions to `true`).
- **Soft staleness on `latest.json` expiry:** When `clock_synced == true` and `wall_clock_unix > latest.expires_at_unix`, do **not** hard-fail or fall back to live APIs all at once. Surface a plain status note naming the snapshot date and age (for example, `"Atlas snapshot 2026-12 is more than 45 days old"`), keep serving cached facts, and continue fetching authentic shards from the verified generation.
- **Hard stops:** Root document expiry when `clock_synced == true` (`wall_clock_unix > root.expires_at_unix`), signature/Merkle/digest mismatch, unsupported `min_client_schema`, or anti-rollback/equivocation violation are hard stops. Never fail open to unsigned or unverified bytes.

### 4.6 Future Optional Extension: Delegated Monthly Pointer Key (v1.x)

V1 requires no online build key. If unattended monthly builds are ever wanted in v1.x, a delegated key could sign **only** `/v1/latest.json` (scoping `pointer_seq` monotonicity within a root-controlled `generation_epoch: u64` so a compromised delegated key cannot poison recovery). Because v1 root documents strictly enforce `deny_unknown_fields`, adding `pointer_keys` and `generation_epoch` requires an explicit versioned root schema bump (`schema_version = 2` on the root payload) with a coordinated client upgrade path before any v2 root document is published. Because shards authenticate via inline BLAKE3 Merkle proofs rooted in `manifest.json`, adding or removing a delegated pointer key still changes zero shard or manifest bytes.

---

## 5. Wire Envelopes: `RMA1` Shards and Content-Addressed Blobs

### 5.1 `manifest.json` Structure

`manifest.json` is plain UTF-8 JSON (`<= 256 KiB`), authenticated by `latest.manifest_blake3` online, and by a digest that the reader is given, if it is given one, offline. It contains no path strings for namespaces:

```json
{
  "schema_version": 1,
  "generation_id": "2026-12",
  "unicode_version": "16.0.0",
  "created_at_unix": 1796083200,
  "namespaces": {
    "1": {
      "n_shards": 131072,
      "depth": 17,
      "merkle_root": "4a91...64hex...",
      "dict": { "blake3": "8f20...64hex...", "dict_id": 1001, "wire_bytes": 41280, "raw_bytes": 65536 },
      "optional": false
    },
    "7": {
      "n_shards": 8192,
      "depth": 13,
      "merkle_root": "7b0e...64hex...",
      "dict": null,
      "optional": false
    },
    "32": {
      "n_shards": 4096,
      "depth": 12,
      "merkle_root": "1c44...64hex...",
      "dict": null,
      "optional": true
    }
  },
  "blobs": {
    "vocab_mb_attrs": { "blake3": "3d11...64hex...", "wire_bytes": 9299, "raw_bytes": 42180 }
  },
  "changed_in_gen": null
}
```

Manifest validation rules:
- Every key in `namespaces` MUST be a canonical non-zero-padded base-10 string for a nonzero `u16` `ns_id` (`^[1-9][0-9]*$`, parsing into `1..=65535`; reject `"0"`, `"01"`, `" 1"`, leading `+`, or duplicates).
- Each namespace entry MAY include `"optional": true` (default `false` when omitted). V1 clients ignore unknown `ns_id`s **only when `"optional": true`** (allowing future Layer 3 or minor overlay additions without breaking v1 hubs) and **fail closed** on any unknown `ns_id` where `"optional": false` or omitted. Known `ns_id`s always map through the compiled-in registry table and never turn manifest keys into paths.
- Keys in `blobs` are logical labels only (validated as `^[a-z0-9_]{1,64}$`) and are never interpolated into URL or filesystem paths; blobs are always fetched strictly by `/v1/blobs/{blake3_hex}.zst`.
- For each namespace: `n_shards` MUST be a power of two (`1 <= n_shards <= 1_048_576`), `depth <= 20`, and `(1u32 << depth) == n_shards` (shard filenames span `00000`..`fffff`).
- `changed_in_gen` is reserved (`null` in v1) for optional v1.1 composable per-generation change filters (`{ "blake3", "wire_bytes", "raw_bytes", "algo": "bf8-v1" }`).

### 5.2 Compact `RMA1` Shard Envelope and Inline BLAKE3 Merkle Proof

Every sharded data file at `/v1/{gen}/{ns_path}/{sid:05x}.bin` has a fixed **14-byte header**, followed by `depth * 32` bytes of sibling BLAKE3 hashes, followed by `payload_bytes`:

| Offset | Size | Field | Encoding / Validation Rule |
|---:|---:|---|---|
| `0` | `4` | `magic` | ASCII `b"RMA1"` (`52 4D 41 31`) |
| `4` | `1` | `depth` | `u8` — MUST equal `manifest.namespaces[ns_id].depth` (`<= 20`) |
| `5` | `1` | `flags` | `u8` — bit 0 (`0x01`): zstd compressed; bit 1 (`0x02`): uses namespace zstd dictionary. Bits `2..7` MUST be `0`. Reject `(flags & 0x02) != 0 && (flags & 0x01) == 0`. |
| `6` | `4` | `dict_id` | `u32` LE — MUST be `0` if `(flags & 0x02) == 0`; MUST be nonzero and equal `manifest.namespaces[ns_id].dict.dict_id` if `(flags & 0x02) != 0`. |
| `10` | `4` | `uncompressed_len` | `u32` LE — exact decompressed payload length; MUST be `<= max_decompressed_bytes` (`1 MiB`). |
| `14` | `depth * 32` | `proof_siblings` | `[[u8; 32]; depth]` ordered bottom-to-top (`level = 0` is leaf sibling; `level = depth - 1` is root child sibling). |
| `14 + depth * 32` | remainder | `payload_bytes` | Exact remaining bytes (`file_bytes.len() - 14 - depth * 32`). Single zstd frame if `flags & 0x01 != 0`; raw payload bytes if `0` (requiring `payload_bytes.len() == uncompressed_len`). |

**Inline Merkle proof verification (strictly BEFORE decompression):**

```text
leaf = blake3(
    b"ritornel-atlas-v1-leaf\0"
    || u16_le(ns_id)
    || u32_le(shard_id)
    || u8(flags)
    || u32_le(dict_id)
    || u32_le(uncompressed_len)
    || payload_bytes
)

node = leaf
for level in 0..depth:
    if (shard_id >> level) & 1 == 0:
        node = blake3(b"ritornel-atlas-v1-node\0" || node || proof_siblings[level])
    else:
        node = blake3(b"ritornel-atlas-v1-node\0" || proof_siblings[level] || node)

require node == manifest.namespaces[ns_id].merkle_root
```

**Concrete example (`albums`, `ns_id = 1`, `n_shards = 131,072`, `depth = 17`, `shard_id = 0x004a2`):**
- File path: `/v1/2026-12/albums/004a2.bin`.
- Header + proof: `14 + 17 * 32 = 558` bytes before `payload_bytes`.
- `level = 0` checks bit 0 of `0x004a2` (`0`), hashing `node || sibling[0]`; `level = 1` checks bit 1 (`1`), hashing `sibling[1] || node`; after 17 BLAKE3 compressions `node` must match `manifest.namespaces["1"].merkle_root`.
- Proofs and headers are some 1.7% of the atlas.

### 5.3 Content-Addressed Blobs (`/v1/blobs/{blake3_hex}.zst`)

Dictionaries, vocabularies, optional future change filters, and overflow records live at `/v1/blobs/{blake3_hex}.zst` with **no `RMA1` header** and **no generation binding**. Each file is a bare single-frame `zstd` stream authenticated strictly by:

```text
require blake3(wire_bytes) == expected_blake3
```

- For dictionaries and vocabularies, `expected_blake3` and `raw_bytes` come from `manifest.json`. Dictionaries are not bound to a generation. A build trains its own, and a cached one can be used again whenever a manifest names the same digest.
- For overflow records, `expected_blake3` (or the ordered list of page hashes) and `raw_bytes` come from the verified shard's overflow stub (`record_kind == 1` in [`schema.md`](schema.md)). Publisher blob GC must preserve every blob in the full transitive closure across retained generations (manifest blobs plus all shard overflow `b` and `p[]` hashes, per Section 3.2).

---

## 6. Bounded Decompression and Resource Limits

A reader accepts one `zstd` frame of known size and dictionary, and nothing after it.

### 6.1 Mandatory `zstd` Decode Gate

Every compressed shard or blob — **whether fetched over HTTPS, read from `file://`, or read back on a local disk cache hit** — MUST pass all seven steps in order (never trust unverified bytes from the rebuildable disk cache):

1. **Wire size cap:** Reject if `wire_bytes.len() > max_compressed_bytes` for its object class.
2. **Cryptographic check:** Verify inline Merkle proof (`RMA1` shard) or `blake3(wire_bytes) == expected_blake3` (blob) **before** calling any `zstd` routine.
3. **Single-frame integrity:** Verify `payload.starts_with(&0xFD2FB528u32.to_le_bytes())` AND `find_frame_compressed_size(payload) == Ok(payload.len())`. This rejects concatenated frames, skippable frames (`0x184D2A50..=0x184D2A5F`), and trailing bytes.
4. **Known content size equality:** Require `get_frame_content_size(payload)` to return `Ok(Some(size))` with `size <= max_decompressed_bytes`. For shards, single blobs, and meta blobs, require `size == expected_uncompressed_len`. For chunked overflow pages (`{"p": [...], "n": raw_bytes}`), require strict XOR on the stub (exactly one of `"b"` or `"p"` — reject objects containing both or neither), require each page's frame content size to be present (`1 <= size <= 1 MiB`), accumulate the running total with checked arithmetic (`checked_add`) rejecting any step where `running_sum > 16 MiB`, and verify final `running_sum == raw_bytes`. Never trust `uncompressed_len` or `raw_bytes` to bypass the class cap.
5. **Dictionary-ID verification:** Read the frame header's `dict_id` before decoding:
   - If `flags & 0x02 != 0` (shard with dictionary): require frame `dict_id != 0`, `frame_dict_id == header.dict_id == manifest.dict.dict_id`, and attach the already-verified dictionary (decoded without a dictionary, `<= 64 KiB`).
   - Otherwise (dictionary-less shard, blob, dictionary itself, or overflow): require `frame_dict_id == 0`. Reject recursive dictionary loading unconditionally.
6. **Window bound:** Set `decoder.window_log_max(class_window_log_max)` **before** reading any bytes so a crafted frame header cannot request libzstd's 128 MiB default window.
7. **Bounded read and exact length:** Read via `decoder.take((max_decompressed_bytes + 1) as u64).read_to_end(&mut out)` and require `out.len() == expected_page_or_object_len` (and exact final `sum == raw_bytes` across chunked overflow pages).

### 6.2 Per-Class Resource Limits

| Object Class | `max_compressed_bytes` | `max_decompressed_bytes` | `window_log_max` | Notes |
|---|---:|---:|---:|---|
| Control JSON (`root`, `latest`) | `64 KiB` | n/a | n/a | Uncompressed UTF-8 JSON; `signatures <= 32` (`root`), `<= 16` (`latest`); nesting `<= 32`. |
| Generation `manifest.json` | `256 KiB` | n/a | n/a | Uncompressed UTF-8 JSON; hash-pinned by `latest.manifest_blake3`. |
| Dictionary blob | `64 KiB` | `64 KiB` | `16` (64 KiB) | Bare `.zst`; `dict_id == 0` on outer frame; nonzero embedded zstd dict ID matches manifest. |
| Normal shard (`RMA1`) | `256 KiB` | `1 MiB` | `20` (1 MiB) | `max_records_per_shard = 16,384`; `max_key_bytes_parse = 2,048` (compiler emits `<= 1,024`). |
| Overflow blob (single) | `4 MiB` | `16 MiB` | `24` (16 MiB) | Strict XOR with `"p"`; no recursive stubs. |
| Overflow page (chunked) | `1 MiB` | `1 MiB` | `20` (1 MiB) | `1 <= p.len() <= 16`; per-page frame content size present and `<= 1 MiB`; checked running sum `<= 16 MiB`; final `sum == n`; strict XOR with `"b"`; no recursive stubs. |
| Meta blob (vocab / future filter) | `4 MiB` | `16 MiB` | `24` (16 MiB) | Bare `.zst`; hash-pinned in `manifest.json`. |

Concurrency bound: limit active concurrent `zstd` decoders to at most `4` per server process so peak decoding RAM stays bounded on headless single-board hubs.

---

## 7. Local `file://` archives

The root of a local archive holds `v1/` as in section 3.1, or `manifest.json` with its namespaces and `blobs/` directly. It needs no signing keys; a reader can pin an exact snapshot by the BLAKE3 of its manifest.

- **Refuse network URLs and remote `file://` authorities:** A local reader rejects `https://`, `http://`, and any non-local `file://` authority (accepting only local paths or `file:///...`, never `file://remotehost/...`).
- **State and cache isolation:** Never reads or writes online high-water marks `(root_version, pointer_seq, manifest_blake3)`. Uses a separate cache namespace keyed by `manifest_blake3`.
- **Path and filesystem safety:** All opens resolve strictly under a held archive root using only compiled-in `ns_path` values, `{sid:05x}.bin`, and `{blake3_hex}.zst`:
  - **Unix:** Hold the archive root as an open `dirfd`, walk every directory component relative to that `dirfd` via `openat(..., O_RDONLY | O_NOFOLLOW | O_DIRECTORY)` and open every target file with `openat(..., O_RDONLY | O_NOFOLLOW | O_NONBLOCK)` so a FIFO never blocks the thread before `fstat`. Immediately call `fstat(fd)` and require `S_ISREG(mode)` before reading.
  - **Windows** (not implemented: `atlas-reader` refuses to open an archive there)**:** Reject UNC paths (`\\server\share`, `\\?\UNC\...`), reject `FILE_ATTRIBUTE_REPARSE_POINT` on every walked directory and file, open non-blocking, and require `GetFileType(handle) == FILE_TYPE_DISK` before reading.
- **Full cryptographic integrity on local bytes:** Even without root signatures, the reader verifies every shard's `RMA1` header, inline BLAKE3 Merkle proof against `manifest.json`, every blob's BLAKE3 hash, and every `zstd` bound.

---

## 8. What a hub has to keep to

The provider that reads the atlas for a hub belongs to the hub. These rules come with the format:

1. **Candidates, never decisions.** The atlas answers a search with every candidate it has at each stage, and says where a list was cut, a length was at its limit, or a disc is not the first of its release ([`schema.md`](schema.md), section 4). Whoever asks decides what matches, and whether two candidates are too close to choose between.
2. **"Not there" and "not available" are different answers.** A verified shard without a key proves that this snapshot does not have it. A failed download, a `404` on a shard in range or a proof that does not check says nothing, and is never kept as an absence.
3. **A credit part is taken whole.** `mb_p` and `dc_p` of one snapshot are never mixed with rows from a live API. A newer snapshot replaces an older one.
4. **State.** A verified root rotation (section 4.3) and an accepted pointer (section 4.4) are two separate atomic writes, and one refresh runs at a time.
5. **The cache of shards and blobs is disposable,** and every hit is checked like a download (section 6.1). Vocabulary blobs that kept facts refer to are kept with those facts.
6. **One lookup or refresh stays on one snapshot,** and starts over if that is retired on the way.
7. **People come first.** What a person decided in their library outranks the atlas, and an entity that is gone from a newer snapshot is looked up in `redirects` and `gid_redirects` before anything is concluded.

---

## 9. Verification and Acceptance Gate

Before anything is served over HTTPS, the compiler and the reader must pass:
1. **Golden vectors (positive and negative):** Independent compiler-generated and reader-verified fixtures for `SignedJson` (bad padding, unknown field, duplicate JSON key, duplicate `key_id`, duplicate pubkey with distinct `key_id`, non-canonical Ed25519 `S`, 32-signature disjoint root rotation, `> 16` signatures rejected on `latest.json`), root-chain walks (valid multi-step, step cap `> 32`, missing old quorum, missing new quorum, fresh-install `pinned_root_blake3` equivocation check), `manifest.json` validation (non-canonical `"01"` namespace key rejection, unknown optional vs unknown required namespace), `RMA1` Merkle proofs (bit flip in every header field, swapped `shard_id`, swapped `ns_id`, wrong `depth`, bit 1 set without bit 0), and `zstd` bounds (128 MiB window frame, concatenated frames, skippable frame, content-size mismatch, recursive dictionary, overflow `"b"`/`"p"` XOR violation, checked overflow sum overflow/mismatch, corrupted disk cache hit rejection).
2. **Property tests and scheduled fuzzing:** Deterministic `proptest` suites in `cargo test` covering envelope, Merkle, and framing decoders, complemented by a scheduled `cargo-fuzz` job.
3. **Deterministic crash/restart and OS-safety tests:** Root rotation verified before `latest.json` fails (confirming root state persists across restart), equal-`pointer_seq` idempotency vs equivocation rejection, concurrent refresh serialization, `clock_synced == false` 1970 boot recovery and post-NTP re-check, one-file rollback (`pointer_seq` advancing to prior `manifest_blake3`), mid-refresh crash recovery without stale records, generation eviction mid-lookup, transitive blob GC retention across rollback targets, and local-archive symlink, nonblocking FIFO, remote `file://` authority, and Windows UNC/reparse-point rejection.
