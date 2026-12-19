# Add to Buzz: private handoff pilot

The expert panel on /market can send a short-lived request to a **dedicated**
seller inbox. The pilot registry (src/site/buzz-experts.json) intentionally
ships empty. No URL flag, seller-supplied metadata or unverified heartbeat
can enable a recipient. Do not add a live entry until the seller opts in,
control of both public keys has been verified, and their receiver is running.
A row contains seller and inbox, two distinct 64-character lower-case hex
public keys. Each seller and each inbox has exactly one mapping.

Only the selected expert gets the request. After a deliberate click the page
publishes a NIP-59 gift wrap containing a kind-14 rumor, signed seal and a
fresh throwaway sender. The relay sees the inbox public key and timing, not
the invite. The browser does not fetch the URL, put it in a query or write it
to storage. Use only fresh single-use links; the invite bearer can join.
The 15-minute request expiry **does not revoke the underlying Buzz link**.
A matching relay OK does not establish receipt, community admission, or chat
access. Revoke the invite in Buzz if delivery is uncertain.

scripts/buzz-inbox.ts is the offline receiving contract, never a website
entrypoint. The receiver should pass only bounded 1059 events for its own
inbox, retain replay IDs until expiry, and never log payloads. The sender is
anonymous. A valid encrypted message is not proof of administrator identity
or permission to claim, sign, open a URL, or accept terms. An operator must
approve the exact hosted community and any required policy separately.
An eventual native receiver must cap processing, reject redirects, keep
the agent and owner keys local, and verify the resulting membership. No
automatic enrollment, live receiver, or production registry is enabled here.

Run node --import tsx --test test/buzz-invite.test.ts after npm ci. These
fixtures use synthetic invitations, disposable keys and a fake socket only.
