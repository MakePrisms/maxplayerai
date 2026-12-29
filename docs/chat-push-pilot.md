# Web Push pilot: Maxplayer Chat

Both switches default off. This is independent of Buzz mobile push and agent webhooks.
Never put subscription endpoints, authorization headers, request bodies or tokens in access logs.
Use a dedicated HTTPS test origin, test accounts and a non-production relay for the first run.

1. **Compatibility release first.** Deploy the compatibility build at
   `a2611921b032403ba223ff99aff305e3162cb7ec` (relay-v30 plus the catalog
   change). Do not use the original feature branch's first commit: it predates
   relay-v30's triage configuration. Verify the release tag is an ancestor of
   main before switching, as described in [Deployment](DEPLOYMENT.md).
   This build adds the three
   web_push tables to the pending and approval-forward lists everywhere (relay, deletion
   executors and operator tools). Do not apply migration 100035 until this is complete.
   After migration, older binaries must not auto-migrate. Roll back by disabling the
   feature rather than rolling back the schema.
2. Apply 100035 and deploy the new relay. Generate a dedicated P-256 signing key
   once outside the repository, for example with 'umask 077' and
   'openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 | openssl pkcs8 -topk8 -nocrypt -outform DER -out vapid.der'.
   Mount the PKCS#8 DER file read-only at WEB_CHAT_PUSH_KEY_FILE, set
   WEB_CHAT_PUSH_SUBJECT to an operator mailto: URL and WEB_CHAT_PUSH=1.
   Use the same persistent VAPID key and relay identity on every instance.
   WEB_CHAT_PUSH_PREVIOUS_KEY_FILE can temporarily keep the previous key available
   during rotation; returning clients must subscribe again. Allow direct public
   HTTPS egress to fcm.googleapis.com, updates.push.services.mozilla.com and
   web.push.apple.com only. Other push providers are not yet supported.
3. Forward /v1/chat/push/{key,register,confirm,settings,test,revoke,focus} to the same
   relay origin used in the browser's NIP-98 signatures. The bundled production
   rewrite targets relay.maxplayer.ai; replace it AND configure the corresponding
   relay URL for an isolated test deployment. Enforce ingress limits per client IP
   (particularly register, test and capability routes). Do not trust arbitrary
   forwarded IP headers. Verify GET /v1/chat/push/key returns enabled and the public
   key, never the private key. Build web/account with WEB_CHAT_PUSH=1.
4. Open /chat, allow the new worker to activate, enable notifications and expect
   one setup banner and an enabled state. The updated relay defaults new subscriptions
   from the updated PWA to All messages. Older clients or relays keep the legacy
   mentions default for initial teams. Existing preferences are not migrated.
   From a second member send plain text (notify); switch to Mentions & replies,
   then send plain text (quiet), a picker mention (notify) and a direct reply (notify). Test with chat
   closed, focused at latest, scrolled up, muted and in All messages mode.
   Check tap destination and draft preservation. Test logout, account switch,
   revoked OS permission, membership removal and a second device. Repeat on
   installed iOS Home Screen, Android Chrome, desktop Firefox, Chrome and Safari.
   Record actual receipt, not just provider acceptance. Apply migration 100037 after 100036 before deploying a relay with
   previews. New clients default Message previews to On at setup. Existing
   devices and old clients stay off. Enable previews on one device only. Verify
   the team, sender and short text there, generic alerts on the second device,
   and generic alerts after turning previews off again. The encrypted push
   includes the preview only for opted-in devices. The OS can retain alerts
   that it has already displayed.
5. Monitor buzz_web_push metrics and provider failures. Push is best effort and
   expires in ten minutes. Disable WEB_CHAT_PUSH on all relays and restart to
   discard queued sends; leave revoke available. Disable the web build flag and
   rebuild. In-flight provider notifications cannot be recalled.
