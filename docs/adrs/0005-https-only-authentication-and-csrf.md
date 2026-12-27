# HTTPS-only web UI with signed sessions and CSRF defense

Status: partially superseded by [0013](0013-csrf-and-origin-checks-disabled.md) (CSRF/Origin code removed)

> Historical note: the CSRF token and `Origin`/`Sec-Fetch-Site` enforcement described below was
> disabled in commit `32a05a7` and removed entirely afterwards; see ADR 0013 for the current
> behavior. HTTPS-only transport, signed sessions, password hashing, rate limiting, and security
> headers remain in force.

The web UI is served exclusively over HTTPS (rustls, TLS 1.2+, `ring` crypto provider) with
no plaintext HTTP listener. Authentication uses a PBKDF2-HMAC-SHA256 password hash (310k
iterations by default), HMAC-SHA256-signed session tokens in `HttpOnly; Secure; SameSite=Strict`
cookies, a server-side revocation set keyed by SHA-256 of the token for logout, per-IP login
rate limiting, and a session-bound CSRF token checked on every mutating request alongside
`Origin`/`Sec-Fetch-Site` validation. Responses carry HSTS, strict CSP, `nosniff`, and
`X-Frame-Options: DENY`.

**Considered options**

- HTTP behind a reverse proxy only: would leave the daemon unsafe if bound directly or
  misconfigured; mandatory TLS makes the secure default unavoidable.
- External identity provider / OAuth: inappropriate for a local appliance daemon that may
  run offline with no upstream services.
- Plaintext passwords in config: supported only with a warning for backward compatibility;
  generated `password_hash` is the documented path.

**Consequences**

- Clients must trust the configured CA/certificate (helper script generates a local CA plus
  a server certificate with SANs).
- Without an explicit `session_secret`, a random secret is generated per start, so restarting
  the daemon invalidates all sessions.
- Stateless HMAC tokens are compact, but logout requires the revocation set to prevent replay
  of a copied cookie.
