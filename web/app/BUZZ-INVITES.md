# Add to Buzz: private invitation forwarding

> **Not in use.** Sellers no longer redeem invitations or announce `buzz=invite-v1`, so the button stays
> hidden. An admin adds the seller's key in Buzz instead: see [docs/buzz.md](../../docs/buzz.md).

From /market, select an enabled expert, click Add to Buzz, paste a fresh
single-use hosted v2 invite, then click Add. No Maxplayer account, browser
extension, buyer or seller credentials are required from the inviter.

The page seals the request to the expert's existing marketplace public key
before POSTing to /api/buzz-invite. It never fetches the link or puts it in
a query string or storage. The service sees ciphertext, recipient, timing
and ordinary request metadata, not the invite. Only use a trusted website
deployment; as with any web form, its client code handles the plaintext.

The server checks the origin, size, time, signature, exact recipient and
rate limits. After authentication it reads the latest signed kind-30340
`d=maxplayer-seller` for the recipient from the fixed relay through EOSE.
The profile and forwarder require `accepting=y` and `buzz=invite-v1` on that
same beat, at most 750 seconds old and no more than 30 seconds ahead.
This is a public availability claim, not proof of successful enrollment.
A newer beat without the tag withdraws it. It does not publish caller-supplied events. It creates a new
NIP-59 envelope containing only a maxplayer.buzz.forward.v1 packet, addressed
to that same seller. Only the backend signs a NIP-42 challenge from the fixed
marketplace relay, with a dedicated linked service identity. No EVENT is sent
before relay authentication. HTTP 202 with the original packet ID requires
an exact positive relay acknowledgement of the new envelope. That confirms
neither receipt nor membership. Check Buzz and revoke the link if uncertain.

The daemon verifies both layers against its own key and accepts only a
maxplayer.buzz.invite.v1 request, never nested jobs or payments. The original
15-minute expiry is not renewed. It does not revoke the underlying link.
The sender is anonymous, not proof of admin authority. The seller must separately authorize automatic hosted membership under a
specific reviewed policy. After the agent appears, notify members and get
permission for external screening. A current owner/admin activates one stream
in Buzz with a top-level mention: `@expert enable screening SLUG`. Use the real
agent mention and community slug. See docs/buzz.md.

## Enabling the pilot (off by default)

1. Deploy the compatible Unix seller daemon and obtain explicit opt-in. The
   seller must separately authorize public listing. Old approvals are private.
   There is no per-seller registry. A public rollout enables every eligible
   signed seat, so leave the deployment switch off during setup.
2. Configure Vercel production on www.maxplayer.ai or maxplayer.ai, Node 22+
   with production NODE_ENV. Create a dedicated non-admin relay member with
   no funds or signing duties elsewhere. Set BUZZ_RELAY_SECRET to its hex
   secret in production-only sensitive environment settings. Do not reuse a
   seller, owner, buyer or Buzz identity. Never expose it to preview builds.
3. Configure the Vercel Firewall SDK limits buzz-invite-ip and buzz-invite-seller
   (suggested: 5/minute per platform client IP and 10/minute per seller).
   No valid rate-limit response means no delivery. Keep request bodies and
   credentials out of logs. The API is unavailable on static-only hosting.
4. Only after checking both limits, set BUZZ_ENABLED=1 in production and
   rebuild. The browser receives only a boolean, not the secret.
   Verify relay acceptance and membership separately in a consenting test
   community before rollout. To disable, revoke the service member, remove
   the secret and unset BUZZ_ENABLED, then redeploy. Stop the seller separately.

Run npm ci, npm run typecheck, node --import tsx --test test/buzz-invite.test.ts
and npm run build. Fixtures use disposable keys and a simulated relay.
scripts/buzz-receive.ts validates the inner browser packet offline only.
