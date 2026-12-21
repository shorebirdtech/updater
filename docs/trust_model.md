# Updater trust model

## Principles

1. **App neither needs nor trusts Shorebird's servers.** The update check runs
   after launch and every failure falls back to the last patch that booted or
   the base release, so a broken or vanished server never breaks a launch. App
   package contents (e.g. IPA, APK) are trusted and are used to verify server
   responses.
2. **TLS only identifies the server, does not keep secrets.** TLS today protects
   the whole answer for a release without a key, and rollbacks, "no patch
   available" and the offered patch number for one with a key. Nothing the
   updater sends or receives is secret. We trust TLS today, but plan to move
   away from this trust (to an http model like Chrome) in the future.
3. **Client is intentionally simple.** It defends itself against misbehaving
   servers, but does not try to work around any misbehavior of servers or bad
   networks.
4. **Disk is a cache, not a source of truth.** The updater's files are soft
   state. Each update reconciles them against the latest patch check, verified
   against the key in the app package; anything that doesn't match is
   discarded and fetched again. An installed patch is trusted at boot, which
   relies on the OS keeping other apps out of the app's storage (true on
   mobile, not on desktop).

Prior to Oct 2026, patch-signing was optional, off by default and TLS was the
default source of patch identity. As of Oct 2026, in part in response to
eMudhra cert leaks, we sign all patches by default and are moving away from
trusting TLS at all.

## Out of scope

- A compromised or rooted device, or a compromised OS.
- The app store and the platform's app signing, which protect the app binary,
  the base release and `shorebird.yaml`.
- The customer's build machine, and their signing key when they bring their
  own.
- The engine and the app's own code.
