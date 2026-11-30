# Ferrobase vs PocketBase v0.42.3 — Auth & Security Compatibility Audit

- **Date:** 2026-11-30 (Asia/Shanghai)
- **Worktree:** `/tmp/fb-audit-auth` (branch `lane/audit-auth`)
- **Oracle:** `/Users/zhangjingshi/Documents/projects/ferrobase/target/oracle/pocketbase-go` — `pocketbase-go version (untracked)`, source `/Users/zhangjingshi/Documents/projects/pocketbase` (v0.42.3-1-g022d53e), never modified.
- **Candidate:** `/Users/zhangjingshi/Documents/projects/ferrobase/target/debug/ferrobase` — `ferrobase 0.1.0`, `compat="0.42.3"`.
- **Method:** both binaries run live on **fresh, isolated data dirs** (Go `127.0.0.1:29231`, Rust `127.0.0.1:29232`), every request issued identically to both and raw status/body/headers compared. No repo test, golden, doc, or source assumption was accepted as proof; every claim below is backed by a live probe and/or direct DB/SMTP inspection.
- **Harness artifacts:** `/tmp/fb-audit-probe/` (`results.jsonl` = one record per request pair, `probe.py`, `auth.py`, `mock_smtp.py`, `mock_oauth.py`, per-target SQLite data dirs, captured `.eml`/HTML mails, provider request log). 349 distinct probe labels / 354 recorded request pairs.
- **Excluded probes:** a few early requests whose `{key}` placeholder was unresolved produced paired 404s (B16/R2 first attempts) and one shell-mangled JSON body (long-password test) was re-run via file bodies; those runs are not used as evidence and are absent from the matrix (the re-runs are labelled `B16b`/`R2`/`N10`).
- **Email side effects:** PocketBase v0.42.3 has **no `_mails` collection** (verified: `GET /api/collections/_mails/records` → 404 `Missing collection context.`, and no `_mails` table in either DB). Emails were therefore verified with a **real local SMTP sink** (two isolated ports, Go 2525 / Rust 2526, EHLO/MAIL/RCPT/DATA implemented) and by decoding the captured MIME messages. Provider-side OAuth2 was verified with a **local mock OIDC provider** (token/userinfo/avatar endpoints, PKCE check, error branches) and its request log.

## Verdict

| | |
|---|---|
| **Overall score** | **45 / 100** (weighted subarea subtotal 52, capped at 45 because ≥1 blocker) |
| **Confidence** | **0.80** (high for the probed surface; see §7 for what remains unverified) |
| **Blockers** | 6 |
| **Major** | 6 |
| **Minor** | 9 |

The auth happy paths are largely wire-compatible (auth-methods metadata, refresh, impersonate, OTP/MFA state machines, file tokens, IP whitelist/trustedProxy, rate limits, email-flow tokens and 2-minute resend cooldowns, hidden fields). However the **credential and session security model is not compatible**: password policy/confirmation/old-password checks are absent, passwords >72 bytes are stored **in plaintext**, password changes do **not** revoke tokens, `authRule` is **not enforced at all**, OIDC emails are trusted **without `email_verified`** (account takeover), and OTP guessing has **no attempt limit**. These are not edge cases; each is reachable with a single unauthenticated or self-authenticated request.

---

## 1. Probe matrix (live wire results)

Format: `#ID label — Go status / Rust status — verdict`. "==" means the normalized JSON/status/headers matched (volatile ids, timestamps, JWTs excluded); otherwise the difference is stated. Rows are exact outputs from `/tmp/fb-audit-probe/results.jsonl`, except P34/P35/P38/P41 and the symmetric table in AUTH-03, which were re-confirmed with direct `curl` outside the driver because earlier state mutations made the recorded token comparisons ambiguous (the one-shot commands are in §6).

### 1.1 Superuser & auth-collection basics

| # | Probe | Go | Rust | Verdict |
|---|-------|----|------|---------|
| P01 | `GET /api/collections/_superusers/auth-methods` | 200 | 200 | == (same keys/flags; key order differs) |
| P02 | su `auth-with-password` correct | 200 | 200 | == except **JWT payload key order** (Go `collectionId,exp,id,refreshable,type`; Rust `id,type,collectionId,refreshable,exp`), same claim set and same `exp` |
| P03 | su wrong password | 400 `Failed to authenticate.` | 400 same | == |
| P04 | su unknown email | 400 `Failed to authenticate.` | 400 same | == |
| P05 | su empty body | 400 `identity`+`password` `validation_required` | 400 same | == |
| P06 | su `auth-refresh` | 200 | 200 | == |
| P07 | su token on `/users/auth-refresh` | 403 `The request requires auth record from _superusers collection.` | 403 `...from users collection.` | **DIFF** (message names the authenticating vs. requested collection) |
| P08 | tampered JWT on `auth-refresh` | 401 `The request requires valid record authorization token.` | 401 `Missing or invalid authentication.` | **DIFF** (message) |
| P09 | su impersonates user | 200 | 200 | == (claim `refreshable:false`) |
| P10 | user token impersonates | 403 `The authorized record is not allowed...` | 403 same | == |
| P11 | impersonate nonexistent id | 404 | 404 | == |
| P12 | su impersonates superuser | 200 | 200 | == (`refreshable:false`) |
| P13 | user token lists `_superusers/records` | 403 `Only superusers can perform this action.` | 403 same | == |
| P14 | bad token lists `_superusers/records` | 401 `Missing or invalid authentication.` | 401 same | == |
| P15 | `POST /api/files/token` as su / as user | 200 / 200 | 200 / 200 | == claims `{collectionId,exp,id,type:"file"}`; `exp` = now+~180s both |
| P16 | user token reads su record | 403 | 403 | == |
| P17 | superuser created **via API** `POST /_superusers/records` (valid, 11-char pw) | 200 `"verified":true` | 200 `"verified":false` | **DIFF** (Rust superusers created via API are unverified; auth still works) |

### 1.2 Users collection: auth, records, password handling

| # | Probe | Go | Rust | Verdict |
|---|-------|----|------|---------|
| P18 | `POST /users/records` (su, 12-char pw + confirm) | 200 | 200 | == (record envelope, `verified:false`) |
| P19 | user `auth-with-password` | 200 | 200 | == except JWT key order |
| P20 | user `auth-refresh` | 200 | 200 | == |
| P21 | user reads own record | 200 | 200 | == |
| P22 | user lists `users/records` | 200 (only self) | 200 | == |
| P23 | guest lists `users/records` | 200 empty | 200 empty | == |
| P24 | **guest self-registration** `{email,password,passwordConfirm}` | 200 | 200 | == (empty `createRule` allows self-registration on both) |
| P25 | **create user, 7-char password** | 400 `password:validation_min_text_constraint` "Must be at least 8 character(s)." | **200, record created** | **BLOCKER AUTH-01** |
| P26 | **create user, 1-char password** | 400 same | **200, record created** | **BLOCKER AUTH-01** |
| P27 | **create user, password without `passwordConfirm`** | 400 `passwordConfirm:validation_required` | **200** | **BLOCKER AUTH-01** |
| P28 | **create user, mismatched `passwordConfirm`** | 400 `validation_values_mismatch` | **200** | **BLOCKER AUTH-01** |
| P29 | create user without any password | 400 `password` + `passwordConfirm` required | 400 `password` required only | **DIFF** (minor; Rust never requires confirmation) |
| P30 | **guest registration without `passwordConfirm`** | 400 required | **200** | **BLOCKER AUTH-01** |
| P31 | **guest registration with mismatched `passwordConfirm`** | 400 mismatch | **200** | **BLOCKER AUTH-01** |
| P32 | **guest registration with 1-char password** | 400 min length | **200** | **BLOCKER AUTH-01** |
| P33 | login with `password` value of a "mismatch" registration (Rust only) | n/a (record absent) | 200 | **BLOCKER AUTH-01** (confirm field ignored, password used) |
| P34 | self `PATCH` password **without `oldPassword`** | 400 `oldPassword:validation_required` | **200, password changed** | **BLOCKER AUTH-02** |
| P35 | self `PATCH` password with **wrong `oldPassword`** | 400 `oldPassword:validation_invalid_old_password` "Missing or invalid old password." | **200, password changed** | **BLOCKER AUTH-02** |
| P36 | old auth token after self password change (users) | 401 `Missing or invalid authentication.` | **200** | **BLOCKER AUTH-03** |
| P37 | old auth token `auth-refresh` after password change | 401 | **200 with new token** | **BLOCKER AUTH-03** |
| P38 | tokenKey before/after self password change (DB query) | rotated | **byte-identical** | **BLOCKER AUTH-03** (root cause evidence) |
| P39 | su `PATCH` another user's password → old token use | 401 | **200** | **BLOCKER AUTH-03** |
| P40 | su password change → old **superuser** token on `/api/collections` | 401 | **200 (full admin)** | **BLOCKER AUTH-03** |
| P41 | superuser tokenKey before/after su password change | rotated | **unchanged** | **BLOCKER AUTH-03** |
| P42 | token remains valid after `auth-refresh` with `refreshable:false` (impersonation token) | 200 (`refreshable:false` kept) | 200 | == |
| P43 | create user, **72-char** password | 400 `password:validation_max_text_constraint` "Must be less than 71 character(s)." | **200** | **MAJOR AUTH-04** |
| P43b | create user, **73-char** password | 400 `password:validation_invalid_value` "Invalid value." | 400 `password:validation_max_text_constraint` "Must be less than 71 character(s)" | **DIFF** (both reject; code/message differ) |
| P44 | login with **73-char** password against the 72-char account | 400 (record absent on Go) | **200 (bcrypt truncation)** | **MAJOR AUTH-04** |
| P45 | create user, 100-char password | 400 `password:validation_invalid_value` | 400 `password:validation_max_text_constraint` "Must be less than 71 character(s)" | **DIFF** (code/message, both reject) |
| P46 | create user, 8 CJK chars (24 bytes) | 200 | 200 | == |
| P47 | create user, 24 CJK chars (**72 bytes**) | 200 | 200 | == |
| P48 | **create user, 25 CJK chars (75 bytes)** | 400 `password:validation_invalid_value` | **200; `password` column contains the raw plaintext (25 chars, not `$2`)** | **BLOCKER AUTH-05** |
| P49 | **su `PATCH` password to 25 CJK chars** | 400 | **200; plaintext stored** | **BLOCKER AUTH-05** |
| P50 | **create _superuser_ via API with 25 CJK chars** | 400 | **200; plaintext stored in `_superusers.password`** | **BLOCKER AUTH-05** |
| P51 | login on the plaintext accounts (exact password) | 400 (record absent) | 400 (bcrypt verify fails → permanent lockout) | **BLOCKER AUTH-05** consequence |
| P52 | cross-user record PATCH (u10 token → u8 record) | 404 | 404 | == (updateRule enforced) |
| P53 | identity normalization: upper-case email / surrounding spaces | 400 / 400 | 400 / 400 | == (case-sensitive, not trimmed) |
| P54 | duplicate email (exact and different case) | 400 unique / 200 for case variant | same | == |

### 1.3 Rules: `authRule`, `createRule`, `updateRule`

| # | Probe | Go | Rust | Verdict |
|---|-------|----|------|---------|
| P55 | `PATCH users {"authRule":"verified = true"}` | 200 (persisted) | 200 (persisted identically) | == at write time |
| P56 | **password auth of unverified user under that rule** | 403 `The request doesn't satisfy the collection requirements to authenticate.` | **200 + token** | **BLOCKER AUTH-06** |
| P57 | **`auth-refresh` under that rule with unverified user's token** | 401 `The request requires valid record authorization token.` | **200 + new token** | **BLOCKER AUTH-06** |
| P58 | **authenticated record list under that rule** | 401 | **200** | **BLOCKER AUTH-06** |
| P59 | `createRule` set to non-empty (`@request.auth.id != ""`), guest create | 400 `Failed to create record.` | 400 same | == |
| P60 | `updateRule` (`id = @request.auth.id`) cross-record PATCH | 404 | 404 | == (see P52) |

### 1.4 OTP request / auth / resend limits

| # | Probe | Go | Rust | Verdict |
|---|-------|----|------|---------|
| P61 | `PATCH users {"otp":{"enabled":true}}` then `auth-methods` | 200 / 200 (`otp.enabled:true,duration:180`) | 200 / 200 same | == |
| P62 | `request-otp` known email | 200 `{"otpId":...}` | 200 same | == (mail delivered over SMTP; see §2.7) |
| P63 | `request-otp` unknown email | 200 (dummy otpId) | 200 | == (enumeration protection) |
| P64 | `request-otp` on `_superusers` | 403 `The collection is not configured to allow OTP authentication.` | 403 same | == |
| P65 | `auth-with-otp` wrong code | 400 `Invalid or expired OTP.` | 400 same | == |
| P66 | `auth-with-otp` correct code | 200 (+ record `verified:true`) | 200 (+ `verified:true`) | == |
| P67 | reused OTP | 400 | 400 | == (single-use) |
| P68 | unknown otpId | 400 | 400 | == |
| P69 | empty body | 400 `otpId`+`password` required | 400 same | == |
| P70 | 12 rapid `request-otp` (same user with 2 pre-existing OTPs) | 200 each; fresh `otpId` up to the recent-OTP cap, then the last issued id is reused from request 9 | same behaviour; reuse also starts at request 9 | == (10-recent OTP reuse limit implemented on both) |
| P71 | **6+ wrong `auth-with-otp` attempts on one valid otpId (fresh user)** | attempts 1–5 → 400; **6th+ → 429 "Too many attempts, please try again later with a new OTP."** | attempts 1–10+ → **400 always, never 429** | **BLOCKER AUTH-07** |
| P72 | OTP `length:4` accepted / `length:3` rejected | 200 / 400 (field detail) | 200 / 400 (empty `data`) | == outcome, **DIFF** error detail |

### 1.5 MFA (password → OTP second factor)

| # | Probe | Go | Rust | Verdict |
|---|-------|----|------|---------|
| P73 | `PATCH users {"mfa":{"enabled":true}}` (with password+OTP+OAuth2 enabled) | 200 | 200 | == (`mfa.enabled:true,duration:600`) |
| P74 | `auth-with-password` first step | 401 `{"mfaId":...}` | 401 same | == |
| P75 | second step with **same** method (password+mfaId) | 400 `A different authentication method is required.` | 400 same | == |
| P76 | wrong password + mfaId | 400 `Failed to authenticate.` | 400 same | == |
| P77 | bogus mfaId | 400 `Invalid or expired MFA session.` | 400 same | == |
| P78 | second step via OTP (`otpId`+code+`mfaId`) | 200 | 200 | == |
| P79 | reused OTP after MFA success | 400 | 400 | == |
| P80 | OTP auth without mfaId | 401 + new mfaId | 401 + mfaId | == |
| P81 | mfaId belonging to another record | 400 `Invalid or expired MFA session.` | 400 same | == |
| P82 | mfaId expired (created back-dated 20 min in `_mfas`) | 400 `Invalid or expired MFA session.` | 400 same | == |
| P83 | MFA enabled on single-auth-method collection (`members`) | 400 `validation_mfa_not_enough_auths` (field detail) | 400 `Failed to update collection.` with `data:{}` | **DIFF** (validation detail) |
| P84 | MFA enabled on `_superusers` when Rust had accepted an OAuth2 provider for it (see P132) | 400 (Go had only 1 method) | 200 accepted | **DIFF**, consequence of AUTH-09 |
| P85 | su `auth-with-password` in that state | 200 | 401 + mfaId (no second method usable) | **DIFF**, consequence of AUTH-09 |

### 1.6 Email verification / password reset / email change / resend limits

| # | Probe | Go | Rust | Verdict |
|---|-------|----|------|---------|
| P86 | `request-verification` unverified user | 204 | 204 | == (+1 SMTP mail each) |
| P87 | immediate second request | 204, **no second mail** (2-min cooldown) | 204, **no second mail** | == cooldown parity |
| P88 | unknown email | 204 | 204 | == |
| P89 | already-verified user | 204, no mail | 204, no mail | == |
| P90 | `request-verification` on `_superusers` | 400 `All superusers are verified by default.` | 400 same | == |
| P91 | `confirm-verification` valid token (extracted from mail) | 204 | 204 | == |
| P92 | replay same token | 204 | 204 | == (idempotent on both) |
| P93 | garbage token | 400 `token:validation_invalid_token_claims` "Missing email token claim." | 400 same | == |
| P94 | users token on `_superusers/confirm-verification` | 400 `All superusers are verified by default.` | 400 same | == |
| P95 | `request-password-reset` known email | 204 (+1 mail) | 204 (+1 mail) | == |
| P96 | immediate duplicate request | 204, no second mail (2-min cooldown) | 204, no second mail | == |
| P97 | unknown email | 204 | 204 | == |
| P98 | `confirm-password-reset` valid token, 14-char pw | 204 | 204 | == (login with new password 200 on both) |
| P99 | reset token replay | 400 `token:validation_invalid_token` | 400 same | == |
| P100 | reset with 3-char password | 400 `validation_length_out_of_range` "between 8 and 255" | 400 same | == |
| P101 | reset with mismatched confirm | 400 `validation_values_mismatch` | 400 same | == |
| P102 | reset without confirm | 400 `validation_required` | 400 same | == |
| P103 | reset with garbage token | 400 `validation_invalid_token` | 400 same | == |
| P104 | users token on `_superusers/confirm-password-reset` | 400 `validation_token_collection_mismatch` | 400 same | == |
| P105 | reset with 73-byte password (24 CJK + 1 ASCII) | 400 `password:validation_invalid_value` | 400 `Failed to set new password.` `data:{}` (no field detail) | **DIFF** (error envelope) |
| P106 | **confirm-verification on a collection whose fields lack `created`/`updated` autodate columns (`members`)** | 204 | **400 `An error occurred while saving the verified state.`** | **MAJOR AUTH-08** |
| P107 | **confirm-password-reset on the same collection** | 204 (login with new pw 200) | **400 `Failed to set new password.`** | **MAJOR AUTH-08** |
| P108 | `request-email-change` (auth'd) to new address | 204 | 204 | == (1 mail, to the **new** address only, identical subject) |
| P109 | same, no auth | 401 | 401 | == |
| P110 | same, newEmail belongs to another user | 400 `validation_invalid_new_email` | 400 same | == |
| P111 | same, newEmail equals current | 400 `validation_not_in_invalid` | 400 same | == |
| P112 | `request-email-change` on `_superusers` | 400 `All superusers can change their emails directly.` | 400 same | == |
| P113 | confirm email change with wrong password | 400 `validation_invalid_password` | 400 same | == |
| P114 | confirm email change (valid token + password) | 204; email changed; `verified:true` | 204; same | == (both rotate tokenKey on this path) |
| P115 | confirm email change without password | 400 `validation_required` | 400 same | == |
| P116 | **confirm-email-change on a collection lacking `updated`** | 204 | **400 `Failed to confirm email change.`** (server log: `sqlite error: no such column: updated`) | **MAJOR AUTH-08** |

### 1.7 OAuth2 (mock OIDC provider)

| # | Probe | Go | Rust | Verdict |
|---|-------|----|------|---------|
| P117 | `PATCH users {"oauth2":{...oidc...}}` | 200 | 200 | == |
| P118 | `auth-methods` provider metadata | 200 | 200 | == **fields**: `name, displayName, logo, state, authURL, authUrl, codeChallenge, codeChallengeMethod, codeVerifier`; `S256(verifier)==challenge` verified on both; logo present in `oauth2.providers`, empty in `authProviders` on both. **DIFF**: `authURL` query-parameter *order* (Go: `client_id, code_challenge, code_challenge_method, response_type, scope, state, redirect_uri`; Rust: `response_type, client_id, scope, state, code_challenge, code_challenge_method, redirect_uri`) — same parameters/values |
| P119 | `auth-with-oauth2` new user (PKCE code, verifier from `auth-methods`) | 200 `isNew:true`, name mapped, `verified:true` | 200 same | ==; with PKCE on, both send `code_verifier`+`redirect_uri` in the token request (provider log); both leave `record.avatar` empty for a loopback avatar URL (no download) |
| P120 | repeat same code/providerId | 200 `isNew:false`, same record | 200 same | == |
| P121 | token endpoint returns 400 (`badcode`) | 400 `Failed to fetch OAuth2 token.` | 400 same | == |
| P122 | PKCE code without `codeVerifier` | 400 `Failed to fetch OAuth2 token.` | 400 same | == |
| P123 | userinfo returns 401 | 400 `Failed to fetch OAuth2 user.` | 400 same | == |
| P124 | unknown provider | 400 `validation_invalid_provider` | 400 same | == |
| P125 | missing `code` | 400 `validation_required` | 400 same | == |
| P126 | **new user whose userinfo email has `email_verified` absent (false)** | 400 `email:validation_required` "Cannot be blank." (Go ignores the untrusted email) | **200, record created with that email** | **BLOCKER AUTH-10** (first half) |
| P127 | **existing account `u7@test.local`; provider returns same email with `email_verified` absent** | 400 (`Cannot be blank` — no link, no login) | **200, logs in as u7** (`isNew:false`, record `verified` forced true, external-auth row created) | **BLOCKER AUTH-10** (account takeover) |
| P128 | same but `email_verified:true`, different provider sub | 200, links to existing account by email | 400 `Failed to authenticate.` (state already diverged by P127; unique external-auth index) | **DIFF** (downstream of P127) |
| P129 | same request as P126, with `avatarURL` mapped to a **text** field (`avatarUrlText`) | 400 (`email` required, untrusted email dropped) | 200, `avatarUrlText`=avatar URL | **DIFF**, consequence of AUTH-10 (avatar mapping itself matches once the email is trusted) |
| P130 | `createData` name override (provider returns no email) | 400 `email` required | 400 same | == |
| P131 | linking OAuth2 to a logged-in user (`Authorization` token) | 200 `isNew:false` | 200 same | == |
| P132 | **`PATCH _superusers {"oauth2":{...}}`** | 200 but **silently ignored**: stored `enabled:false, providers:[]` | 200 and **persisted/enabled** | **MAJOR AUTH-09** |
| P133 | `auth-with-oauth2` on `_superusers` in that state | 403 `The collection is not configured to allow OAuth2 authentication.` | 400 `Failed to authenticate.` | **DIFF**, consequence of AUTH-09 |
| P134 | `GET /api/oauth2-redirect?state=bogus&code=x` | 307 `Location: ../_/#/auth/oauth2-redirect-failure` | 307 same | == |
| P135 | `POST /api/oauth2-redirect` form | 303 same Location | 303 same | == |
| P136 | provider configured with `pkce:false` → `auth-methods` | 200, no challenge/verifier | 200 same | == |
| P137 | **token-endpoint client authentication** (mock log) | HTTP **Basic** (`Authorization: Basic`) | **`client_id`/`client_secret` in the POST body** | **MAJOR AUTH-11** (providers that require Basic-only client auth will fail; unverified against real vendors) |

### 1.8 JWT, file tokens, IP whitelist/trustedProxy, rate limits, hidden fields, config

| # | Probe | Go | Rust | Verdict |
|---|-------|----|------|---------|
| P138 | JWT `alg:none` token on records | 401 | 401 | == |
| P139 | HS256 token signed with wrong secret | 401 | 401 | == |
| P140 | wrong-secret token on `auth-refresh` | 401 `The request requires valid record authorization token.` | 401 `Missing or invalid authentication.` | **DIFF** (message) |
| P141 | expired auth token (collection `authToken.duration:10`, waited 12 s) | 401 | 401 | == |
| P142 | expired token on `auth-refresh` | 401 (same message diff as P140) | 401 | **DIFF** (message) |
| P143 | file token used as API auth | 401 | 401 | == |
| P144 | file token on `auth-refresh` | 401 (message diff) | 401 | **DIFF** (message) |
| P145 | `PATCH authToken.duration:1` | 400 with `authToken.duration.validation_min_greater_equal_than_required` detail | 400 `Failed to update collection.` `data:{}` | **DIFF** (validation detail) |
| P146 | protected file, no token | 404 | 404 | == |
| P147 | protected file, valid file token | 200 (identical PNG bytes) | 200 | == |
| P148 | protected file, **auth** token | 404 | 404 | == |
| P149 | protected file, token for another record | 404 | 404 | == |
| P150 | unprotected file, no token | 200 | 200 | == |
| P151 | superuser IP whitelist `["10.0.0.1"]`, su login from 127.0.0.1 | 403 `You are not allowed to perform this request.` | 403 same | == |
| P152 | whitelist enforced on *existing* su token (`GET /api/collections`) | 403 | 403 | == (whitelist applies to all su requests) |
| P153 | settings PATCH while not whitelisted | 403 | 403 | == (self-lockout is symmetric) |
| P154 | trustedProxy `X-Forwarded-For`, `useLeftmostIP:false`, XFF `1.2.3.4, 10.0.0.1` | 200 | 200 | == (right-most IP) |
| P155 | same, XFF `10.0.0.1, 1.2.3.4` | 403 | 403 | == |
| P156 | `useLeftmostIP:true`, XFF `10.0.0.1, 1.2.3.4` | 200 | 200 | == (left-most IP) |
| P157 | `useLeftmostIP:true`, XFF `1.2.3.4, 10.0.0.1` | 403 | 403 | == |
| P158 | trustedProxy enabled, no header | 403 | 403 | == |
| P159 | rate limits on (`*:auth` 2 req/3 s), 5 rapid logins | 400,400,**429**,429,429 `Too Many Requests.` | identical | == (no `Retry-After` on either) |
| P160 | `excludedIPs:["127.0.0.1"]`, 4 rapid logins | 400,400,400,400 | identical | == |
| P161 | `?fields=id,password` / `?fields=id,tokenKey` on a record | 200, only `id` | 200, only `id` | == (hidden fields never serialized) |
| P162 | su record GET/list keys | no `password`/`tokenKey` | same | == |
| P163 | `passwordAuth.enabled:false`: `auth-with-password` / `request-password-reset` / `auth-methods` | 403 / 400 / 200 (`enabled:false`) | 403 / 400 / 200 | == |
| P164 | username-identity collection (`identityFields:["username"]`): `auth-methods`, username login, email login, `identityField:"username"`, invalid `identityField:"email"`, upper-case username | 200 `usernamePassword:true` / 200 / 400 / 200 / 400 with `validation_in_invalid` / 400 | 200 / 200 / 400 / 200 / **400 `data:{}`** / 400 | == except **DIFF** (validation detail lost) |
| P165 | default list ordering (`GET /users/records?sort=`, 50/page) | ascending/insertion order (oldest first) | **different, unsorted order (first row newest)** | **DIFF** (pagination stability; also visible on `_superusers/records`) |
| P166 | email templates: subject/text/html for OTP, verification, reset, email change, auth alert | see §2.7 | see §2.7 | **DIFF** (text alternatives lose link URLs; auth alert missing) |

---

## 2. Findings

### BLOCKER AUTH-01 — Password policy and confirmation are not enforced on record create/update

**Evidence:** P25–P33. Go rejects 7-char and 1-char passwords (`validation_min_text_constraint`, "Must be at least 8 character(s)."), requires `passwordConfirm` on every auth-record create, and rejects mismatches (`validation_values_mismatch`). Rust returns **200 and creates the record** in all four cases. Because it also accepts guest self-registration with an empty `createRule` (P24), an anonymous caller can register `{email, password:"x"}`. Where `passwordConfirm` is supplied and differs, Rust silently uses `password` (P33: login with the `password` value succeeds).

**Root cause:** `crates/ferrobase-api/src/records.rs:2013-2048` (`prepare_auth_values`) just deletes `passwordConfirm` and hashes `password`; the auth-record create/update path never validates min length, confirmation presence or equality.

**Impact:** Weak-password and confirmation-bypass on self-registration, admin-created users and password updates — the exact validations Go enforces. It also means the API accepts payloads Go rejects, so a client validated against Go will see divergent behaviour.

### BLOCKER AUTH-02 — `oldPassword` is never checked for self-service password change

**Evidence:** P34/P35. Go: missing `oldPassword` → 400 `validation_required`; wrong `oldPassword` → 400 `validation_invalid_old_password`. Rust: both **200**, password changed (login with the new password succeeds). `oldPassword` appears in the Rust tree only as a reserved field name in `crates/ferrobase-schema/src/collection.rs:1040`; there is no validation code (`grep oldPassword` in `crates/ferrobase-api` returns nothing).

**Impact:** A stolen/leaked short-lived token (or any XSS on a logged-in client) is enough to permanently take over an account by setting a new password without knowing the old one. Go explicitly prevents this.

### BLOCKER AUTH-03 — Password change does not revoke sessions (tokenKey not rotated)

**Evidence:** P36–P41 plus a clean, symmetric direct-curl reproduction (fresh user on each binary, `PATCH` with the correct `oldPassword`):

| | status | `tokenKey` | old token on `GET /records` | old token on `auth-refresh` |
|---|---|---|---|---|
| Go | 200 | **rotated** | 401 | 401 |
| Rust | 200 | **byte-identical** | **200** | **200 (new token issued)** |

The same holds without `oldPassword` and when a superuser sets the password (P39/P40): after a superuser password change, Rust still accepts the old **full-admin** JWT on `/api/collections` and `/api/collections/_superusers/auth-refresh`. Go rotates `tokenKey` on password *or* email change (`core/record_model.go:1449-1457`) and the old token becomes 401.

Note the Rust model is fine where rotation happens: `email change` and `password-reset confirm` do rotate `tokenKey` (P114, and observed in DB), so this is a missing rotation specifically in the records create/update password path.

**Root cause:** no equivalent of `onRecordSaveExecute`'s tokenKey comparison/refresh; `prepare_auth_values` only substitutes the hash.

### MAJOR AUTH-04 — bcrypt boundary: 72-char passwords accepted, 73-char passwords authenticate (truncation)

**Evidence:** P43/P44. Go's password field enforces max 71 runes by default (`core/field_password.go:196-201`) and then bcrypt's 72-byte limit. Rust accepts 72 ASCII chars and stores an ordinary `$2a$10$` hash; logging in with **73 chars** (same first 72 bytes) returns 200 — bcrypt truncation is exposed as an accepted credential. At 73+ chars both reject on create, but with different codes (`validation_max_text_constraint` in Rust vs `validation_invalid_value` in Go, P-b73).

**Impact:** Data incompatibility (accounts creatable in Rust that Go would reject) and a password-matching surprise at the 72-byte boundary. Distinct from AUTH-05, which is the >72-byte path.

### BLOCKER AUTH-05 — Passwords longer than 72 bytes are stored **in plaintext** (and lock the account)

**Evidence:** P48–P51, DB inspection (Rust DB; the Go DB has **zero** rows whose `password` does not start with `$2`):
```
u72@test.local      | $2a$10$...        (72 ASCII chars, hashed — fine)
u2@test.local       | 密密密密密密密密密密密密密密密密密密密密密密密x  (25 chars / 73 bytes, raw; set via superuser PATCH)
ucjk25@test.local   | 密密密密密密密密密密密密密密密密密密密密密密密密密  (25 chars / 75 bytes, raw)
cjk73@test.local    | 密密密密密密密密密密密密密密密密密密密密密密密x  (25 chars / 73 bytes, raw)
_superusers/su-cjk@test.local | 密密密密密密密密密密密密密密密密密密密密密密密x  (raw plaintext superuser password)
```
Go rejects these with 400 (`validation_invalid_value` / bcrypt `ErrPasswordTooLong`). Rust returns **200** on create, on superuser PATCH, and when creating a **superuser via API**; the plaintext lands directly in the `password` column. Such accounts cannot authenticate (bcrypt verify fails → 400), so they are permanently locked out until an admin resets them.

**Root cause:** `crates/ferrobase-api/src/records.rs:2039-2041` (in `prepare_auth_values`, declared at line 2013):
```rust
if let Ok(hash) = ferrobase_auth::password::hash_password(&password) {
    data.insert("password".to_owned(), Value::String(hash));
}
```
When `hash_password` returns `PasswordTooLong` (correctly, per `crates/ferrobase-auth/src/password.rs:39-56`, `MAX_PASSWORD_BYTES = 72`), the error is discarded and the original plaintext value stays in `data` and is persisted.

**Impact:** Plaintext credential storage at rest (including a superuser), account lockout, and a divergence from Go that would surface as a corrupted DB during any migration/export. This is the single most severe finding.

### BLOCKER AUTH-06 — `authRule` is not enforced at all

**Evidence:** P55–P58. With `authRule = "verified = true"` stored identically in both collections:
- Go password auth → 403 `The request doesn't satisfy the collection requirements to authenticate.`
- Rust password auth → **200 + token**; `auth-refresh` → 200; authenticated record listing → 200.
`grep auth_rule` in `crates/ferrobase-api` returns **zero** hits; the field exists only in the schema layer and its round-trip tests (`crates/ferrobase-schema/tests/roundtrip.rs`).

**Impact:** Any deployment that uses `authRule` as a security gate (e.g. block unverified users, block banned/cancelled accounts, restrict by tenant) is silently unprotected in Ferrobase, while the config reads back as if enforced. This is a policy bypass, not a cosmetic difference.

### BLOCKER AUTH-07 — OTP guessing is unlimited (no per-record attempt limiter)

**Evidence:** P71 (`D24` burst): Go returns 429 `Too many attempts, please try again later with a new OTP.` from the 6th wrong code (internal limiter 5 attempts / 180 s per record, see Go `apis/record_auth_with_otp.go:57`). Rust returns `400 Invalid or expired OTP.` for **every** attempt (10/10 tested). There is no attempt-counter code in `crates/ferrobase-api/src/otp_api.rs`.

**Impact:** An attacker can brute-force `auth-with-otp` online. Default OTP length is 8 digits (hard), but the OTP length is configurable (length 4 accepted by both, P72) and the API allows unlimited attempts; the only brake is the optional per-IP rate-limit setting (`*:auth` 2/3 s), which is **disabled by default** and bypassable with IP rotation. This turns a 4-digit OTP configuration into a trivial account takeover.

### MAJOR AUTH-08 — Auth flows fail on collections without `created`/`updated` autodate fields

**Evidence:** P106/P107/P116. Creating an auth collection whose `fields` do not include autodate `created`/`updated` (legal on both: `PATCH /api/collections/users {"fields":[...]}` and `POST /api/collections` with custom fields both produce a table without those columns) yields:
- `confirm-verification` → Go 204, Rust **400 `An error occurred while saving the verified state.`** (server log: `sqlite error: no such column: updated`)
- `confirm-password-reset` → Go 204 (new password works), Rust **400 `Failed to set new password.`**
- `confirm-email-change` → Go 204, Rust **400 `Failed to confirm email change.`**
Generic record PATCH/INSERT still works on both, and email-change/reset on the default `users` collection (which has `created`/`updated`) work identically — so the failure is in auth helper SQL that hardcodes `updated` (`crates/ferrobase-api/src/email_api.rs:840` `set_verified`, `:866` `set_password`, `:894` `set_email`).

**Impact:** Email verification, password reset and email change are completely broken for schemas without autodate fields, silently from the client's perspective (400, no useful body). Go handles these schemas.

### MAJOR AUTH-09 — OAuth2 configuration is accepted for `_superusers` where Go refuses it

**Evidence:** P132/P133, P84/P85. Go's `PATCH _superusers {"oauth2":{...}}` returns 200 but the saved collection still has `oauth2.enabled:false, providers:[]` (Go forbids OAuth2 for superusers; the config is dropped). Rust persists the provider, enables OAuth2, and only rejects the actual sign-up at auth time with a generic 400 `Failed to authenticate.` (Go would return 403 "not configured"). Because Rust now counts two auth methods, it also accepts MFA on `_superusers` where Go rejects it (P84), after which superuser logins return 401+`mfaId` with no usable second factor (P85).

**Impact:** Exposes a dashboard-visible, security-sensitive configuration that has no effect (except to break/lock the superuser login flow). Inconsistent failure mode, and a latent risk if any future code path creates superusers through the OAuth2 submit flow.

### MAJOR AUTH-10 — OIDC/OAuth2 email is trusted without `email_verified` → account takeover

**Evidence:** P126/P127. With the mock OIDC userinfo returning `{"sub":"sub-hijack","email":"u7@test.local"}` (no `email_verified`):
- Go: 400 — Go's OIDC provider only assigns `AuthUser.Email` when `email_verified` is truthy (`tools/auth/oidc.go:110-112`), so it tries to create an email-less record and fails validation.
- Rust: **200** — it looks up `u7@test.local`, **logs in as that existing user** (`isNew:false`), forces `verified:true` and creates an `_externalAuths` row for `sub-hijack`.

Root cause: `crates/ferrobase-api/src/oauth2_api.rs:771` `let email = find(&["email", ...])` with no provider-specific trust rule; the generic mapper is used for OIDC too.

**Impact:** Anyone who can control/point at an OIDC provider (self-hosted IdP, or any provider that lets a user set an unverified email) can claim a victim's address and be logged into the victim's Ferrobase account — including accounts whose email was never verified. This is a direct account-takeover primitive and also affects P128/P129 (state divergence afterwards). Go's behaviour is the security baseline here.

### MAJOR AUTH-11 — OAuth2 token exchange uses client credentials in the request body

**Evidence:** mock provider request log: for every exchanged code Go sends `Authorization: Basic base64(client_id:client_secret)` (logged `style: "basic"`), Rust sends `client_id`+`client_secret` as POST form fields (`style: "params"`) and never the Basic header. Both succeed against the permissive mock, but RFC 6749 §2.3.1 recommends Basic and some providers are known to accept **only** Basic client authentication.

**Impact:** OAuth2 login against such providers will fail with `Failed to fetch OAuth2 token.` in Ferrobase while working in PocketBase. Not exercised against real vendor endpoints in this audit (see §7).

### MAJOR AUTH-12 — Validation error payloads lose field-level `data` detail

**Evidence:** P83, P105, P145, P164, P72. Examples:
- `PATCH users {"authToken":{"duration":1}}`: Go `data.authToken.duration = {code:"validation_min_greater_equal_than_required", message:"Must be no less than 10."}`; Rust `data:{}`.
- `identityField:"email"`: Go `data.identityField = {code:"validation_in_invalid"}`; Rust `data:{}`.
- create collection with username identity but no unique index: Go `data.passwordAuth.identityFields = {code:"validation_missing_unique_constraint", message:"The field username doesn't have a UNIQUE constraint."}`; Rust `data:{}`.
- reset with >72-byte password, MFA single-method rejection, OTP length 3: same pattern.

Validations that *are* implemented return the same field-level detail as Go (password min-length and `passwordConfirm` mismatch on the reset path, unique email, token claims), so the loss is selective rather than systemic — but it breaks clients that branch on `error.data.*.code` (the official SDK exposes `error.data`) and the dashboard's field-level error display.

### MINOR findings

| ID | Finding | Evidence |
|----|---------|----------|
| AUTH-13 | JWT payload **byte/order differs** (Go alphabetical: `collectionId,exp,id,refreshable,type`; Rust struct order: `id,type,collectionId,refreshable,exp`). Header identical (`{"alg":"HS256","typ":"JWT"}`), claim **set** and `exp` identical, signature therefore different. Semantics compatible; only byte-for-byte comparison or signature re-derivation by a proxy would notice. | P02, P19, file token P15 |
| AUTH-14 | `auth-refresh` invalid/expired/tampered/file-token error message differs: Go `The request requires valid record authorization token.` vs Rust `Missing or invalid authentication.`; su-token-on-users refresh names different collections (`_superusers` vs `users`). Status/data identical. | P07, P08, P140, P142, P144 |
| AUTH-15 | Superusers created **via API** are `verified:false` in Rust vs `verified:true` in Go (P17). Auth is unaffected but the record/API output and future "verified" gates diverge. | P17 |
| AUTH-16 | 100-char password error code/message differs (`validation_invalid_value` vs `validation_max_text_constraint`), and the 72-char boundary differs (AUTH-04). | P43, P45 |
| AUTH-17 | OAuth2 `meta.expiry` is truncated to whole seconds in Rust (`...:00.000Z`) vs Go millisecond precision (`...:45.088Z`); `authURL` query-parameter order differs. | P119, P120, P118 |
| AUTH-18 | Collection JSON emits `"mimeTypes":null`, `"thumbs":null`, provider `"extra":null` where Go emits `[]`/`{}` (observed after a minimal fields/providers PATCH). Type-sensitive clients (`field.mimeTypes.includes(...)`) can throw. | P118/P121 config echo, P117 |
| AUTH-19 | Default record **list ordering** differs: Go returns ascending/insertion order, Rust a different (non-ascending) order for the same collection and page size. Affects `?sort=`-less pagination of `users/records` and `_superusers/records`. | P165 |
| AUTH-20 | Create-without-password validation reports only `password` in Rust vs `password` **and** `passwordConfirm` in Go (consistent with AUTH-01). | P29 |
| AUTH-21 | Raw JSON **key order** differs across most collection/settings/auth responses (Go sorts keys; Rust serializes struct order). Semantic JSON equality holds everywhere except the specific diffs above. | e.g. P01, P18, P117 |

### 2.7 Email templates and contents (verified through the SMTP sink)

- **Verification email**: identical subject (`Verify your Acme email`), identical recipients, and **HTML bodies equal after normalizing the JWT and a leading blank line** (Go 2585 B / Rust 2584 B for the same token payload set). The inline JWT payload differs only in claim order.
- **`text/plain` alternative loses every link URL in Rust.** Captured MIME parts:
  - Go (489 chars): `Click on the button below to verify your email address. [Verify](http://localhost:8090/_/#/auth/confirm-verification/<jwt>)`
  - Rust (186 chars): `Click on the button below to verify your email address.\r\nVerify` — no URL at all.
  Same for password reset (`Reset password`, Go 469 chars with the link vs Rust 162 chars without) and email change (`Confirm new email`, Go 527 chars with the link vs Rust 182 chars without). Text-only clients and any tooling that scrapes the token from the text part break against Ferrobase. Root cause: `crates/ferrobase-jobs/src/mailer/message.rs:354` (`html_to_text`) drops attributes; its test at `message.rs:600-617` only asserts tag stripping/whitespace, never link preservation.
- Go keeps the trailing spaces its HTML template introduces (quoted-printable `=20`), Rust trims them — cosmetic.
- **Password-reset and email-change mails** matched on subject/recipient/counts: reset ("Reset your Acme password"), email change ("Confirm your Acme new email address") sent to the **new address only**, one mail per request, on both.
- **The 2-minute request cooldown matched**: two `request-verification` calls 1 s apart produced exactly **one** SMTP message per binary (same for password reset).
- **Auth alert ("Login from a new location") is not implemented in Rust.** Collection config exposes `authAlert.enabled:true` plus its template, `_authOrigins` exists in the schema (`crates/ferrobase-core/src/system.rs:281`), but nothing writes origins and no alert mail is ever sent. Reproduced with a fresh user: first login recorded an origin (Go `_authOrigins` row; Rust 0 rows, ever), then a login from a second IP (`X-Forwarded-For: 7.7.7.7`, trustedProxy on) → **Go sent `Login from a new location`** whose text contains `2026-11-30 12:49:06.314Z - 7.7.7.7 curl/8.7.1`; **Rust sent nothing** (`_authOrigins` stayed at 0 rows). This removes a security-notification control PocketBase users rely on.
- `_mails` collection does not exist in v0.42.3 on either side (`GET /api/collections/_mails/records` → 404 on both), so SMTP capture was the only mail-store equivalent; documented here instead of DB inspection.

## 3. Test-integrity observations

The repo's tests/goldens were not used as evidence, but their blind spots explain how the blockers survived:

1. **The differential suite is auth-thin.** `tests/compat/cases` contains 140 cases across 19 files; the only auth cases are `auth-methods` (2) and `auth_password` success/invalid (`tests/compat/cases/30_auth_methods.json`, `40_auth_password.json`). There is **no** case for password policy/confirmation, `oldPassword`, tokenKey rotation, `authRule`, OTP/MFA, OAuth2, email content or auth alerts. The `git log` line "docs: 140/140 differential status" therefore says nothing about the auth surface.
2. **Goldens normalize away the very fields that diverge.** `tests/compat/diff_api.py` normalizes ids/tokens/timestamps and compares JSON; tokenKey rotation and JWT byte layout are invisible to it. A golden could pass while session invalidation is entirely absent.
3. **The only "password too long" test covers the reset path, not record create/update.** `crates/ferrobase-api/src/email_api.rs:2326` asserts that a 72-char password fails `confirm-password-reset` — true, because `set_password` propagates the hash error. The same file even asserts that a reset rotates `tokenKey` (`email_api.rs:2385`, "password change must rotate tokenKey") — an assertion that is **false for the records PATCH password path** (AUTH-03). The record create/update path (`prepare_auth_values`, P48–P50) has **no test** and silently stores plaintext, so the passing reset tests give false confidence about both password-length handling and rotation.
4. **`auth_flow.rs` tests primitives, not wiring.** `crates/ferrobase-auth/tests/auth_flow.rs` covers JWT/MFA/OTP composition and file-token signing with `NOW`/`TOKEN_KEY` constants; it cannot catch missing API-level rotation (AUTH-03) or missing `oldPassword`/`authRule` enforcement (AUTH-02/06).
5. **`html_to_text` is tested only for tag stripping and whitespace** (`crates/ferrobase-jobs/src/mailer/message.rs:600-617`); no test asserts that a link URL survives conversion, and no email test asserts the `text/plain` part. The email-flow tests (`email_api.rs`) extract tokens from `message.html`, never from `message.text` — so the broken text alternative is untested by construction.
6. **`authRule` has schema round-trip tests but no enforcement test** (`crates/ferrobase-schema/tests/roundtrip.rs:271,290`), and `authAlert` only has a settings-template clone test (`crates/ferrobase-api/src/settings_test.rs:223`). Schema-level coverage reads as feature support.
7. **`_authOrigins` is declared as a system collection** (`crates/ferrobase-core/src/system.rs:281,300`) with a `COLLECTION_NAME_AUTH_ORIGINS` constant (`crates/ferrobase-auth/src/lib.rs:72`) but no writer/test, so the auth-alert feature looks implemented at the storage layer.
8. **OTP tests cover single-use/reuse but not attempt throttling** (`crates/ferrobase-api/src/otp_api.rs`, 16 tests) — no test would fail if the 5/180 s limiter is absent, and it is.

---

## 4. Subarea scores

| Subarea | Score | Basis |
|---|---|---|
| auth-with-password (su + auth collections) | 62 | envelope/claims match; password policy, oldPassword, verified flag, JWT order |
| auth-refresh & session lifecycle | 40 | refresh works; no invalidation, authRule bypass, message diffs |
| impersonate | 92 | statuses, claims (`refreshable:false`), error branches match |
| auth-methods metadata | 95 | fields/flags/state/PKCE identical; authURL parameter order only |
| OTP request/auth & resend limits | 50 | state machine, single-use, enumeration, 10-OTP reuse match; **no attempt limiter** |
| MFA password/OTP flow | 78 | all state transitions match; validation-detail loss; `_superusers` coupling |
| Email verification | 55 | tokens/cooldowns/idempotency match; text link loss; missing-`updated` failure |
| Password reset | 55 | flow matches; text link loss; missing-`updated` failure; error detail |
| Email change | 55 | flow matches (incl. tokenKey rotation); text link loss; missing-`updated` failure |
| OAuth2 providers/metadata/state/PKCE | 85 | metadata, S256 challenge derivation, state/verifier, pkce toggle, redirect statuses match |
| OAuth2 callback/linking/avatar/errors | 35 | flows match, but unverified-email takeover, Basic auth style, su config acceptance |
| JWT claims/order/semantics/expiry/invalid | 78 | semantics/expiry/invalid identical; byte order and one message differ |
| Token invalidation | 12 | password change leaves tokens alive (users and superusers) |
| File tokens | 90 | claims, 180 s expiry, protected/unprotected, cross-record 404 match |
| Superuser IP whitelist / trustedProxy | 95 | whitelist deny/allow, all-request enforcement, leftmost/rightmost, missing header |
| Rate limits | 90 | default rule, 429 body, excludedIPs match (no Retry-After on either) |
| Password hashing / bcrypt | 18 | cost `$2a$10$` matches, but plaintext >72 B, 72-char acceptance, truncation |
| Hidden fields | 95 | password/tokenKey never serialized (records, fields param, su views) |
| Auth record create/update rules + password handling | 32 | create/update rules match; password handling and authRule are broken |
| Email templates/contents + authMethods config | 62 | HTML/subjects match; text links lost; auth alert missing; method flags match |
| **Weighted subtotal / overall** | 52 → **45** | security-weighted; overall capped at 45 due to blockers |

**Confidence: 0.80.** High confidence for every finding above (each reproduced live, most corroborated by direct DB or SMTP/OAuth log inspection). Remaining uncertainty is about surfaces this audit could not fully exercise — see §7.

---

## 5. Risk ranking (what to fix first)

1. **AUTH-05** plaintext password storage (superuser included) — data breach + lockout.
2. **AUTH-10** OIDC unverified-email account takeover.
3. **AUTH-06** `authRule` not enforced (policy bypass).
4. **AUTH-01/02** password policy, confirmation and old-password checks absent.
5. **AUTH-03** no session revocation on password change (and full-admin token after su reset).
6. **AUTH-07** unlimited OTP guessing.
7. **AUTH-08** auth flows broken on legal schemas without autodate fields.
8. **AUTH-09 / AUTH-11 / AUTH-12** OAuth2 config & client-auth style, validation-envelope fidelity.
9. Remaining minors (messages, ordering, null-vs-empty, expiry precision, verified flag).

---

## 6. Reproduction notes

- Data dirs: `/tmp/fb-audit-probe/data-go`, `/tmp/fb-audit-probe/data-rs` (initialised fresh for the audit; servers were later stopped, data left in place). Superuser `a@test.local` / `pass12345678` on both; Go on `127.0.0.1:29231`, Rust on `127.0.0.1:29232`.
- SQLite evidence: `sqlite3 /tmp/fb-audit-probe/data-rs/data.db "select email,substr(password,1,14),length(password) from users"` and the same for `_superusers` — the plaintext rows are `u2@test.local`, `ucjk25@test.local`, `cjk73@test.local` and the `_superusers` row `su-cjk@test.local`.
- One-shot checks (independent of the probe driver):
  - `PATCH /api/collections/users/records/{id}` with `{"oldPassword":"wrong","password":"changedpass123","passwordConfirm":"changedpass123"}` → Go 400, Rust 200.
  - `PATCH` with `{"password":"changedpass123","passwordConfirm":"changedpass123"}` → Go 400 (oldPassword required), Rust 200.
  - Same request replayed on `/api/collections/users/auth-refresh` with the pre-change token → Go 401, Rust 200.
  - `authRule:"verified = true"` + unverified user login → Go 403, Rust 200.
  - 25 CJK-char password create → Go 400, Rust 200 with raw password in the DB.
- Probe harness (kept out of the worktree): `/tmp/fb-audit-probe/` — `probe.py`, `auth.py`, `mock_smtp.py`, `mock_oauth.py`, `results.jsonl` (349 labels), captured mails and OAuth log.

## 7. Coverage limitations

- OAuth2 was exercised against one **mock OIDC provider** (plus the metadata/redirect endpoints). Per-vendor quirks (Apple form_post/secret JWT, GitHub email privacy, providers that require Basic-only client auth) were **not** tested against live vendor endpoints; AUTH-11's practical impact is therefore reasoned, not observed.
- File-token **expiry** was observed only as an `exp` claim (+180 s) consistent between binaries; waiting out the window was not done (the expired-token path was covered with auth tokens instead).
- Rate-limit windows were probed within a single short window; long-window accounting, multi-IP audiences and realtime rate limits weren't exercised.
- SMTP transport was a plain local sink (no TLS/STARTTLS, no AUTH) — transport-level differences (TLS negotiation, auth methods) are unverified.
- Some flows depend on state that earlier defects perturbed (e.g. `u7` was taken over by AUTH-10, which changed later OAuth2 results); those cases are labelled as consequences above, not independent findings.
- No concurrency/race testing, no DB-level migration/import test for the plaintext rows, and no fuzzing of the JWT/OTP parsers.

---

*Read-only audit: no product code was modified. The single committed artifact is this report.*