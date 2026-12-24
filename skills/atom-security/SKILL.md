---
name: atom-security
description: Secure code and audits. For auth, user input, secrets, uploads and dependencies.
---

# Secure by construction

Ask of each change: who can send this, what do they control, and what is the worst they could do with it?

## Method

1. List the ways in: requests, files, environment, messages, webhooks, and content fetched from elsewhere.
2. Follow untrusted data from each one to where it does something: query, shell, path, HTML, URL, deserialiser, log.
3. At each such place, check that the rule below holds.
4. Prove a finding with a harmless input on a local copy. Never test systems you weren't asked to test.

## Rules

- **Queries:** bound parameters only. Names of tables or columns come from an allow-list.
- **Commands:** pass an argument list, no shell. Put `--` before user values.
- **Paths:** resolve fully, then check the result is still inside the allowed folder. Mind symlinks and archive entries.
- **HTML:** escape for the place it lands in. Avoid raw HTML; if you must, sanitise with a maintained library. Add a content security policy.
- **Outgoing URLs:** allow-list hosts, refuse private and link-local addresses, check again after redirects.
- **Deserialising:** plain data formats with a schema. Never pickle, `eval` or YAML that can build objects.
- **Size and time:** limit body size, counts, depth, run time and attempts.

## Identity and access

- Check permission on the server, on every request, for this exact object: not only "logged in" but "owns this invoice".
- Refuse by default. Take the user and role from the session, never from the request.
- Hash passwords with argon2id, scrypt or bcrypt. Compare secrets in constant time.
- Sessions: random, `HttpOnly`, `Secure`, `SameSite`, renewed at login, ended at logout. Protect state-changing requests against CSRF.
- Tokens: verify signature, algorithm, issuer, audience and expiry.

## Secrets and crypto

- Secrets live in the environment or a secret store, never in code, URLs, logs, errors or client bundles. One that was committed is leaked: rotate it, since deleting the line is not enough.
- Use well-known libraries and authenticated encryption. Use a cryptographic random source for anything that must not be guessed. Don't invent schemes.

## Errors, logs, dependencies

- Tell the user little and the log enough, without personal data or tokens.
- Pin versions, run the ecosystem's audit tool, and add few dependencies. Check the spelling of package names.

## Report

For each finding: where (`path:line`), how it is exploited, what it gives the attacker, the fix. Order by real impact. Separate confirmed from suspected. Say what you did not look at.
