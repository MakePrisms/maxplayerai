# Add to Buzz: private invitation forwarding

From /market, select an enabled expert, click Add to Buzz, paste a fresh
single-use v2 invite, from a community hosted by Buzz or on its own domain, then click Add. No Maxplayer account, browser
extension, buyer or seller credentials are required from the inviter.

The page seals the request to the expert's existing marketplace public key
before POSTing to /api/buzz-invite. It never fetches the link or puts it in
a query string or storage. The service sees ciphertext, recipient, timing
and ordinary request metadata, not the invite. Only use a trusted website
deployment; as with any web form, its client code handles the plaintext.

The server checks the origin, size, time, signature and exact recipient.
It has no rate limit: a seller takes invites one at a time from a bounded
queue. If the form is abused, limit /api/buzz-invite in the Vercel Firewall. After authentication it reads the latest signed kind-30340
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
A link to a community outside Buzz's hosting comes from a stranger, so the seller looks its name up
once, connects only to public addresses and never sends it the owner sign-in. It refuses when it
would have to go through a proxy, which hides where the name leads.
The sender is anonymous, not proof of admin authority: the invite link itself is what lets the
seller in. A seller shows the button only after its operator runs
`maxplayer seller buzz invites on --accept-terms`. See [docs/buzz.md](../../docs/buzz.md).

## Turning the button on (off by default)

1. Turn invites on for each seller that should have the button. There is no list of
   sellers in the website: every seller with invites on gets it.
2. Configure Vercel production on www.maxplayer.ai or maxplayer.ai, Node 22+
   with production NODE_ENV. Create a dedicated non-admin relay member with
   no funds or signing duties elsewhere. Set BUZZ_RELAY_SECRET to its hex
   secret in production-only sensitive environment settings. Do not reuse a
   seller, owner, buyer or Buzz identity. Never expose it to preview builds.
   Keep request bodies and credentials out of logs. The API is unavailable on
   static-only hosting.
3. Set BUZZ_ENABLED=1 in production and rebuild. The browser receives only a boolean, not the secret.
   Verify relay acceptance and membership separately in a consenting test
   community before rollout. To disable, revoke the service member, remove
   the secret and unset BUZZ_ENABLED, then redeploy. Stop the seller separately.

Run npm ci, npm run typecheck, node --import tsx --test test/buzz-invite.test.ts
and npm run build. Fixtures use disposable keys and a simulated relay.
scripts/buzz-receive.ts validates the inner browser packet offline only.
