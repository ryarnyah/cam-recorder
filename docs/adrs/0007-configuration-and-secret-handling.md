# Layered TOML configuration with CLI/env overrides and safe defaults

Status: accepted

Configuration lives in a TOML file with `deny_unknown_fields`, validated on startup with
range checks for every limit and encoder/container combination. CLI flags and `CAMREC_*`
environment variables override selected fields for container and ad-hoc deployments. Password
hashes are preferred over plaintext passwords, config file permissions are checked when a
plaintext password is used, and `session_secret` is randomly generated per run unless
explicitly supplied.

**Considered options**

- Environment-only configuration: awkward for the many structured capture/ring/web/storage
  settings and makes secrets easy to leak via process inspection.
- Dynamic reloading of the whole config from disk: risks mid-flight changes to capture devices
  and TLS certificates; instead, only the ring limits, on-demand persist parameters, and
  recording retention are mutable at runtime via authenticated API (see ADR 0012).

**Consequences**

- A typo in config.toml fails fast rather than silently falling back to defaults.
- Default `duration_secs`, `max_bytes`, JPEG quality, and codec choices are safe for a typical
  USB camera on a local network.
- Omitting `session_secret` is deliberate: sessions do not survive restarts, limiting the
  lifetime of a stolen cookie.
