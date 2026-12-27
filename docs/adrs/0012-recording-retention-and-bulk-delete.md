# Recording retention and bulk deletion

**Status**: accepted  
**Date**: 2026-12-27  
**Decision**: config-driven retention in seconds with background pruning, plus a GUI delete-all action

## Context

Persisted recordings accumulate on disk indefinitely unless removed manually one by one. For a
continuously running camera that may also export on motion triggers, an operator needs a way to
bound stored footage and to clear the whole archive from the web UI.

## Considered Options

1. **Configured retention with in-process pruning (chosen)**: `storage.retention_secs` (0/unset =
   keep forever), checked at startup and every 60 s, plus a runtime API/GUI control in seconds.
   - Pros: no external scheduler, immediate pruning when retention is shortened, works in the
     systemd sandbox, and uses the sidecar metadata already written per recording.
   - Cons: pruning only runs while the daemon is alive; files created while stopped are pruned on
     the next start.
2. **External cron/systemd timer deleting old files**: decouples cleanup from the daemon.
   - Pros: runs even if the daemon is down.
   - Cons: requires host setup, duplicates filename/metadata parsing, and can race with in-flight
     exports; not covered by the hardened service unit.
3. **Per-recording TTL only**: no bulk delete or runtime adjustment.
   - Pros: minimal code.
   - Cons: clearing all recordings still requires one request per file.

## Decision

- `StorageConfig.retention_secs: Option<u64>` (0..=315360000, i.e. 10 years; 0/None disables).
- `PersistManager` stores retention in an `AtomicU64`, prunes at startup and on a 60 s interval,
  and exposes `update_retention()` / `prune_expired()`. Expiration is measured from
  `Recording.created_at_ms` (when the export was written).
- `DELETE /api/recordings` removes all media files and `.json` sidecars in the storage directory;
  `POST /api/retention` sets retention in seconds and prunes immediately. Both are authenticated
  like other mutating endpoints and handled through CSRF/origin middleware (currently disabled;
  see ADR 0013).
- The dashboard's Recordings card shows a **Delete all** button and an **Auto-delete recordings
  after (seconds, 0 = never)** field initialized from `/api/status` `retention_secs`, which is
  loaded from `config.toml`.

## Consequences

- Disk usage is bounded when retention is configured; setting `0` keeps recordings indefinitely.
- Deletion uses `safe_name()` and `symlink_metadata()`, refusing symlinks, directories, and
  hidden entries such as `.tmp`; in-flight exports are unaffected because their work happens in
  `.tmp`.
- Changing retention at runtime takes effect immediately without restarting the daemon, and the
  GUI field disappears only on restart if not saved to `config.toml`.
- Unit and HTTPS integration tests cover bulk deletion, startup/runtime pruning, and validation.
