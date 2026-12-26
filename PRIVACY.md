# Privacy policy

Effective 26 December 2026

The live version is at [handoff.whyknot.dev/privacy](https://handoff.whyknot.dev/privacy).

This policy explains what Handoff (handoff.whyknot.dev and the Windows CLI) handles, why, and how long it stays around. Handoff is run by WhyKnot; email contact@whyknot.dev with any privacy question.

- No user accounts, no ads, no analytics scripts, and no tracking cookies.
- Active sessions stay in relay memory only and stop accepting commands when the host disconnects.
- The host controls every risky action locally and can stop a session at any moment with Ctrl+C or q.

## 1. Session data passing through the relay

To bridge the Windows client and the helper's browser, handoff.whyknot.dev forwards session metadata (machine capabilities and consent categories), queued commands, command output, screenshots or capture results, file downloads requested during support, and local tunnel or web-proxy traffic.

That data is held in memory only while the session is active so the browser viewer can display events and replay recent output. When the host disconnects, pending commands expire and the session closes; we don't keep a permanent database of command histories or files on the relay.

## 2. Local data on the host and viewer

`handoff.exe` writes a local support log on the host Windows PC so the host has a record of what ran. The helper's browser keeps only local UI preferences (such as API docs settings) in browser storage.

## 3. Cookies and supporter credits

Using Handoff sets no cookies.

If you visit `https://handoff.whyknot.dev/supporters` and sign in with Patreon (KnotAProblem) to show your supporter credit across WhyKnot sites, that flow sets a temporary `__Host-patreon-state` cookie during login and an HttpOnly, Secure `__Host-supporter` session cookie while you manage your listing. Display name and exact monthly pledge amount are separate opt-ins, and hiding your name clears both.

## 4. Operational logs and admin revocation

Cloudflare and our server see IP addresses, user agents, and request paths for rate limiting, abuse prevention, and bug fixes. Operational logs are held in memory, sealed with public-key encryption (the decryption key never sits on the server), and deleted after 30 days. An authenticated admin endpoint exists solely to list and revoke stuck or abusive sessions.

## 5. Third parties

We don't sell personal information or share it for advertising. Cloudflare runs in front of handoff.whyknot.dev ([cloudflare.com/privacypolicy](https://www.cloudflare.com/privacypolicy/)), and our hosting provider carries network traffic. Downloading `handoff.exe` redirects to GitHub Releases. Patreon is contacted only if you use `/supporters`.

## 6. Your rights, children, and contact

Depending on where you live, you may have rights to access, correct, or delete personal information we hold. Since Handoff has no accounts and drops session state from memory after disconnect, we usually can't match past sessions to a person. Email contact@whyknot.dev for any request, or if a child under 13 has sent us personal information. See also the [Terms of Service](TERMS.md).
