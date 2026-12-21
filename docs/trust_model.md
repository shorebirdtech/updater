# Updater trust model

## Principles

1. **App doesn't need Shorebird's servers, and checks what they send.** The
   update check runs after launch. A failed check changes nothing, and a patch
   that fails validation or crashes at boot is dropped for the last patch that
   booted or the base release, so a broken or vanished server never breaks a
   launch. App package contents (e.g. IPA, APK) are trusted and are used to
   verify server responses. The server is still trusted for some decisions:
   which signed patch to offer, when to withhold updates, and rollbacks
   (`rolled_back_patch_numbers` uninstalls a patch with no signature check).
   The patch check response itself is not signed; only each patch's hashes are.
   By default Shorebird holds the signing key, so apps trust Shorebird's
   signing service.
2. **TLS identifies the server and hides traffic from the network, but nothing
   the updater sends is a credential.** Requests carry a per-install
   `client_id` and crash reports carry stack frames; TLS keeps those from
   network observers. Without a key in the app package, TLS and the server
   alone decide what code runs. With a key, TLS still protects the rest of the
   patch check: rollbacks, "no patch available" and the offered patch number.
   We trust TLS today. Moving away from it (to an http model like Chrome) would
   first need the patch check response to be signed; every URL must be https
   until then.
3. **Client is intentionally simple.** It detects misbehaving servers and bad
   networks and fails closed (a bad hash, an unexpected response, a stalled
   request), but doesn't try to repair them beyond standard HTTP resume.
4. **Disk is mostly a cache, with some decisions on it.** The updater's files
   are soft state that each update reconciles against the latest patch check.
   Exceptions: an installed patch is kept whatever hash is later offered for
   its number, and a patch marked bad stays bad for that release (a corrupted
   download, e.g. from a TLS-inspecting proxy, can block patch N on that
   device). By default an installed patch is trusted at boot with only a size
   check, which relies on the OS keeping other apps out of the app's storage
   (true on mobile and sandboxed macOS apps, not on Windows, Linux or
   unsandboxed macOS). `patch_verification: strict` re-hashes the code and
   checks its signature at every boot; it needs a key, checks assets by size
   only, and doesn't stop a local attacker swapping in an older signed patch
   or editing state files.

Prior to Oct 2026, patch-signing was optional, off by default and TLS was the
default source of patch identity. As of Oct 2026, in part in response to
eMudhra cert leaks, we sign all patches by default for new releases and are
moving away from trusting TLS at all. Releases built earlier without a key
still depend on TLS alone.

## Out of scope

- A compromised or rooted device, or a compromised OS.
- The app store and the platform's app signing, which protect the app binary,
  the base release and `shorebird.yaml`.
- The customer's build machine, and their signing key when they bring their
  own.
- The engine and the app's own code.
