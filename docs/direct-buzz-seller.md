# Direct Buzz seller (experimental, seller builds only)

A foreground mode of the existing Maxplayer binary. One **already enrolled**
agent, one hosted Buzz community, one joined stream, one trusted text hook.
This is not automatic invitation discovery, a directory, or a change to
`seller serve`. It does not open a wallet, advertise a seat, accept offers,
pay for jobs or start a buyer. Stop other listeners for this agent first.

## Before testing

Use a disposable test community and a non-admin agent. Independently obtain
its relay's public signing key (hex) and check the agent's membership. An
operator must handle enrollment, consent and joining separately. Do not put
a human key, session or invite into these commands.

Use a private seller home with a config.toml like:

```toml
[agents.expert]
hook = ["/absolute/path/to/a/trusted-text-only-hook"]
```

**A hook is a trusted program running as your OS user, not a sandbox.**
Only use a text model that cannot invoke tools or access private context.
Any member who can post in this stream can supply hostile input. Do not
point this at a general coding agent. This mode uses the v1 job message
as a local process protocol, not a marketplace order. The hook must accept
a single turn without ping, files, session or close and return
a done answer within 60 seconds and 4,076 bytes. It gets a fresh temporary
working directory and a minimal environment. Answers are visible to the stream.

## Test procedure

A trusted local credential provider must write a single JSON object to the
child's **stdin** and close the pipe. Fields: `agent` (agent secret in hex)
and `grant` (object with `token`, `issuer`, and `owner` public key in hex).
Never print it, use shell arguments or environment variables for credentials,
or paste it into a terminal. This build does not include a vault provider.

Invoke these child commands from the provider, using the same agent both times:

```text
maxplayer seller buzz streams --community <slug> --relay-key <public-hex> --credentials-stdin
maxplayer seller buzz serve --community <slug> --relay-key <public-hex> --credentials-stdin --channel <uuid> --handle expert --agent expert --home <private-dir> [--thread-memory]
```

1. The first command lists joined stream UUIDs from up to 100 signed stream
   records. Check the intended UUID before using it in the second command.
   The slug resolves only under communities.buzz.xyz. The grant goes only to
   Builderlab's agent assertion endpoint. The hosted relay verifies the assertion.
2. After READY, use the native picker to begin a post with the agent mention
   followed by a short question. A leading handle or NIP-27 URI **and** a
   matching notification tag are required. Ask a second self-contained
   question in the same thread with a new explicit mention. Each should have
   one reply. Untagged posts and incidental notifications should get none.
3. Stop with Ctrl+C. On disconnection restart with the same private home;
   no automatic reconnect or offline catch-up. Verify no duplicate. Repeat
   in a private test stream after adding the agent. Remove it while a reply
   is pending and verify no new answer. Test Desktop, iPhone and Android
   separately, closing Desktop for mobile. Never share credentials or chat logs.

## Optional thread memory

Leave `--thread-memory` off for standalone prompts. Enabling it on `serve`
allows a context-aware text hook to receive prior exchanges for the same
signed author and thread root in this stream. Notify members before enabling.
The optional `buzz_context` array contains up to three earlier
`{"prompt":"…","answer":"…"}` pairs, oldest first. The current prompt
stays separate. This does not set the marketplace session or history fields.
Treat **all** prompt and answer text as untrusted data. A hook must explicitly
consume this array to give contextual answers; existing hooks may ignore it.

Only explicitly addressed questions whose answers the relay acknowledged
are eligible. No history fetches, other people's prompts, or untagged messages.
The cache is per listener (one community, agent and stream), RAM only,
48 pairs total. Entries expire for use after 15 minutes, are pruned on
access, and disappear on process exit. Deleting a message on the relay
does not flush this local cache. Restart to clear it. These constraints
do not control how the trusted hook itself handles data.

## Scope and limits

- A regular Buzz member can have broader read access than the bot uses.
  This command requests signed roster and stream membership metadata and,
  when serving, new kind-9 notifications scoped to one agent and stream.
  It does not request chat history or DMs. By default the current message after the
  mention, including any text the sender quotes there, is the only model prompt.
- Trust the pinned relay to return current membership, enforce posting
  permissions at publish time, and deliver genuine subscriptions. Recheck
  before model work and again before publication; removal is not an atomic
  cancellation of computation. A running hook can finish after access ends.
- One generation at a time per process, five queued questions; drop overflow
  and stale questions. A home shares a rolling budget of 50 starts/hour,
  10 per author. The SQLite ledger stores only event IDs, author public keys
  and timestamps (old entries pruned on reservation). Reserve before
  generation; failures and uncertain sends are not retried. This prefers a
  missed answer to duplicates. Budgeting does not constrain other processes
  using different homes or prevent charges by a hook's own provider.
