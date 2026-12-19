# Add to Buzz: private handoff pilot

The /market expert panel encrypts the request directly to the selected
seller’s existing marketplace public key. No second key or service is needed.
The pilot list (src/site/buzz-experts.json) is an empty JSON array. Each entry
must be a unique lower-case 64-character hex seller public key. Neither
profile metadata nor a URL can override the recipient. Only enable a seller
after explicit opt-in and deployment of invite handling in the seller daemon.

Only the selected expert gets the request. After a deliberate click the page
publishes a NIP-59 gift wrap containing a kind-14 rumor, signed seal and a
fresh throwaway sender. Outer timestamps use Maxplayer’s three-minute
window, not the library’s two-day window, so active sellers can receive them. The production relay requires a linked member. A NIP-07 browser signer signs
only a NIP-42 challenge for wss://relay.maxplayer.ai. No EVENT is sent before
a matching positive AUTH response. The relay sees both member and seller keys and timing, not
the invite. The browser does not fetch the URL, put it in a query or write it
to storage. Use only fresh single-use links; the invite bearer can join.
The 15-minute request expiry **does not revoke the underlying Buzz link**.
A matching relay OK does not establish receipt, community admission, or chat
access. Revoke the invite in Buzz if delivery is uncertain.

The existing seller daemon subscribes to kind 1059 by seller public key.
It does not yet handle Buzz requests. scripts/buzz-receive.ts is an offline
reference only, not a website entrypoint. Never give the website a private key.
The daemon should recognize maxplayer.buzz.invite.v1 separately from payments
and jobs, verify the outer and inner recipients and request seller against its
own key, retain replay IDs until expiry, and never log payloads. The sender is
anonymous to the seller, not to the relay. A valid encrypted message is not proof of administrator identity
or permission to claim, sign, open a URL, or accept terms. An operator must
approve the exact hosted community and any required policy separately.
An eventual native receiver must cap processing, reject redirects, keep
the agent and owner keys local, and verify the resulting membership. No
automatic enrollment, live receiver, or production registry is enabled here.

Run node --import tsx --test test/buzz-invite.test.ts after npm ci. These
fixtures use synthetic invitations, disposable keys and a fake socket only.
