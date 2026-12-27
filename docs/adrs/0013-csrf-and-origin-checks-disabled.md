# CSRF and Origin checks disabled on mutating requests

**Status**: accepted (supersedes the CSRF/Origin enforcement part of [0005](0005-https-only-authentication-and-csrf.md))  
**Date**: 2026-12-27  
**Decision**: rely on `SameSite=Strict` cookies and HMAC-signed sessions instead of CSRF tokens/Origin checks

## Context

ADR 0005 specified a session-bound `X-CSRF-Token` header plus `Origin`/`Sec-Fetch-Site`
validation on every mutating request. In practice the dashboard is served from the same origin
over HTTPS with `HttpOnly; Secure; SameSite=Strict` cookies, and the extra checks complicated
authenticated automation and reverse-proxy setups. Commit `32a05a7` removed the checks in
`Auth::is_valid_mutation()` and `valid_origin()` (both now return `true`), while keeping the
CSRF token generation/cookie/meta tag and `require_auth` session verification.

## Considered Options

1. **Keep CSRF token + Origin/Sec-Fetch-Site enforcement (0005)**: strongest browser CSRF
   defense, but breaks simple scripts and proxied access where headers differ.
2. **Disable CSRF/Origin checks (chosen)**: keep mandatory session authentication, HMAC-signed
   cookies with `SameSite=Strict`, PBKDF2 credential verification, and login rate limiting;
   no CSRF header or Origin field is required for `POST`/`DELETE`.
3. **Optional toggle**: reintroduce configuration complexity for a single-purpose appliance.

## Decision

- `require_auth` verifies the signed session cookie on every protected endpoint; mutating
  requests are no longer rejected for missing/mismatched CSRF headers or cross-origin headers.
- `csrf_cookie()` and the `<meta name="csrf-token">` injection remain for compatibility, and
  `app.js` still sends `X-CSRF-Token` on mutating requests, but the server ignores it.
- `login_post` no longer rejects cross-origin login forms.

## Consequences

- Browser CSRF protection now relies on `SameSite=Strict` cookies (modern browsers do not send
  them on cross-site requests) plus HTTPS-only transport. Cross-site form POSTs from older
  clients that ignore `SameSite` are not blocked by the server.
- Automated `curl`/scripts only need a valid session cookie, not a CSRF token.
- Security notes in `README.md` and ADRs must not claim CSRF/Origin enforcement; ADR 0009's test
  description is updated accordingly.
- Re-enabling CSRF checks would require restoring `is_valid_mutation()` and `valid_origin()`
  and updating the HTTPS integration tests.
