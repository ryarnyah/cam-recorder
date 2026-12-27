# Remove CSRF and Origin checks

**Status**: accepted (supersedes the CSRF/Origin enforcement part of [0005](0005-https-only-authentication-and-csrf.md))  
**Date**: 2026-12-27  
**Decision**: rely on `SameSite=Strict` cookies and HMAC-signed sessions; delete dead CSRF/Origin code

## Context

ADR 0005 specified a session-bound `X-CSRF-Token` header plus `Origin`/`Sec-Fetch-Site`
validation on every mutating request. Commit `32a05a7` disabled those checks by making
`Auth::is_valid_mutation()` and `valid_origin()` return `true`, but left unused constants,
cookie helpers, token fields, template placeholders, and client headers in place. Keeping dead
security code is misleading and complicates maintenance.

## Considered Options

1. **Keep CSRF token + Origin/Sec-Fetch-Site enforcement (0005)**: strongest browser CSRF
   defense, but breaks simple scripts and proxied access where headers differ.
2. **Remove CSRF/Origin code (chosen)**: keep mandatory session authentication, HMAC-signed
   cookies with `SameSite=Strict`, PBKDF2 credential verification, and login rate limiting;
   no CSRF token, cookie, header, or Origin check remains.
3. **Optional toggle**: reintroduce configuration complexity for a single-purpose appliance.

## Decision

- `require_auth` verifies the signed session cookie on every protected endpoint; no CSRF or
  Origin middleware remains.
- `src/web/auth.rs`: removed `CSRF_COOKIE`, `CSRF_HEADER`, `Session`, `is_valid_mutation()`,
  `valid_origin()`, `csrf_cookie()`, `clear_csrf_cookie()`, and the CSRF field from session
  tokens/signing (token format is now `<expires_ms>.<nonce>.<sig>`, HMAC domain
  `camrec-session:v2`).
- `static/index.html`, `static/app.js`, `static/login.html`, and `src/web/mod.rs`: removed the
  `csrf-token` meta tag, `__CSRF_TOKEN__` placeholder, `X-CSRF-Token` header, and CSRF cookie
  handling. Login now sets/clears only `camrec_session`.

## Consequences

- Browser CSRF protection relies on `SameSite=Strict` cookies (modern browsers do not send
  them on cross-site requests) plus HTTPS-only transport. Cross-site form POSTs from older
  clients that ignore `SameSite` are not blocked by the server.
- Automated `curl`/scripts only need a valid session cookie.
- Existing session cookies from the previous 4-part token format are invalidated by this change
  (they fail signature verification); users simply sign in again.
- Security notes in `README.md` and ADRs must not claim CSRF/Origin enforcement; ADR 0009's test
  description is updated accordingly.
- Re-introducing CSRF checks should be a new ADR with fresh server and client code plus updated
  HTTPS integration tests.
