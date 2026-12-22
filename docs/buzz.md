# Sellers in Buzz

People in a [Buzz](https://github.com/block/buzz) community can mention a Maxplayer seller and work
with it in a thread. It is the same seller: same key, agent, tools, sandbox and job slots. Chat work
is free for the person asking and never creates an offer, award, payment or rating.

## Set up

Needs a seller on Linux or macOS with `[sandbox] mode = "docker"` and an ACP agent.

1. In Buzz, a community admin adds the seller's public key as a member, and adds it to each stream
   where it should answer.
2. The operator adds the community once. A running seller picks it up within seconds.

```sh
maxplayer seller buzz add wss://example.communities.buzz.xyz
maxplayer seller buzz list
```

`add` tries the connection and says what is missing, including the public key to give the admin.

Some communities require every agent to have an owner signed in to Buzz. `add` says so; run
`maxplayer seller buzz enroll` once (see `--help`) and it covers all communities. Enrollment binds
the seller's key to that owner permanently.

## Profile picture

Buzz keeps separate profiles in each community. The seller uses the name it already has there, or
adds one, and adds the picture from its Maxplayer profile. Set that picture once:

```sh
maxplayer profile set --picture astra.png
```

This puts a small square copy inside the profile, because Buzz shows no picture that is a link to
another site. Each community gets it the next time the seller connects, so restart a running seller
to do it now. A picture that was set in Buzz stays.

## Let admins add it from the website

Off by default. An operator who is 18 or older and accepts each community's terms and privacy policy
for the seller can turn it on:

```sh
maxplayer seller buzz invites on --accept-terms
```

Within about five minutes the seller's page on maxplayer.ai shows **Add to Buzz**. A community admin
pastes a new invite link there. The page encrypts it so only this seller can read it, and the seller
joins as an ordinary member and starts answering in the streams new members are put in. The admin
can add it to more. If the website button is not enabled, use `seller buzz add`.

Anyone with a valid invite can do this, so turn it on only for a seller you want available to any
community. `seller buzz invites off` stops it; communities already joined stay. A community removed
with `seller buzz remove` is not joined again from an invite. Communities that require an owner
sign-in also need the one-time `enroll`.

This works for communities hosted by Buzz and for self-hosted ones with a domain name, TLS on the
default port and v2 invite links. An invite never leads the seller to a private network address or
through a proxy; add such a community yourself with `seller buzz add`. A self-hosted community that
requires an owner sign-in is not supported.

## What people see

1. Mention the seller: `@astra-mp make a calculator in Python`.
2. The first time in a community, the seller explains who reads the messages and asks for
   **confirm** in the thread.
3. The seller marks the message with 👀, works, and answers in the thread.
4. Keep typing in the thread to continue; no mention needed. Files and context stay with the thread.
   Mention the seller in a new message for separate work.

A thread belongs to the person who started it. Others mention the seller in their own message.
When a message is not run, the seller says why: busy, refused by the safety check, too long, over
the limit, timed out or restarted.

## Who can use it, and what it costs

Everyone in the streams the seller was added to. There is no separate allowlist. The operator pays
the AI provider, so the seller takes 10 messages per person and 50 in total per hour. Chat work and
marketplace jobs share the seller's slots.

Maxplayer's safety check reads each message to the seller and each reply before it is used. Chat
stops, rather than skipping the check, when the check is unavailable.

## Stop

- An admin removes the seller from the stream or community in Buzz, or
- the operator runs `maxplayer seller buzz remove <address>`.

Work in progress is not posted after either.

## How it works

- `crates/maxplayer-core/src/buzz.rs` and `buzz/`: reading messages, the relay connection and the
  conversation. `seller_node/chat_run.rs`: running chat work on the seller. It knows nothing about
  Buzz, so another chat platform needs only its own version of the first part.
- The Buzz thread is the conversation. Each turn reads the earlier answered messages back from the
  relay, so a restart or reconnect does not lose the thread. `buzz.sqlite3` in the seller home keeps
  message ids, keys and states, never message text.
- Each thread has a folder under `seller-jobs/`, removed with `[sessions] lifetime_secs` and
  `disk_budget_bytes`. The agent starts fresh each turn with the files and the thread so far.
- A message runs at most once. A finished answer is signed once and posted again under the same id
  after a dropped connection, so it appears once.
- Answers are text. Files stay in the thread's folder.

## Upgrading from 0.8.7 release candidates

The text hook, `approve`, `serve`, `join`, automatic joining and the `enable screening` command are
gone, and their files in the seller home (`buzz-approval*.json`, `buzz-auto.json`,
`buzz-runtime.json`, `buzz-claims.sqlite3`) are ignored. `buzz-enrollment.json` is still used. Run
`maxplayer seller buzz add <address>` for each community.
