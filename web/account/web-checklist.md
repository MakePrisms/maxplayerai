# Maxplayer Chat installation checks

Use a test identity and an HTTPS deployment serving the unmodified build. Run on Android
Chrome, iPhone Safari, desktop Chrome and Edge, and macOS Safari. Record OS/browser versions.

- [ ] Open chat in a normal tab. Check team navigation, recent-team fallback, explicit
  team links and My account → Open chat. Back up the test key before installation.
- [ ] In a fresh mobile tab, dismiss Add to Home Screen with × and reload. Check
  that it stays hidden. In a second fresh tab with clear storage, open the guide,
  close it, and check that it also stays hidden. Check Chrome with and without
  a native install prompt. Check the manual steps in Firefox and Samsung Internet
  on Android. On a wide screen, tap links beside both ends of the tip and check
  that they open. Confirm typing and connection notices take priority.
- [ ] From Teams → Install app check backup guidance, dismissal and installation.
  On iPhone compare the Share and Add to Home Screen illustration with Safari.
  Check the launcher icon, standalone chrome and absence of install prompts in-app.
- [ ] Start with and without existing storage. If prompted, choose Sign in and import
  the backup. Compare the public account ID. No replacement key should appear.
- [ ] Select a less recent team, close and relaunch. Open a different team link.
  Check the picker, back navigation via account links, landscape safe areas, keyboard,
  scrolling and sending. Pending invites should never open automatically.
- [ ] On mobile, receive messages in two other teams. Check for one red dot on the
  team menu. Open the menu, then read each team. The dot should disappear only
  after you read the last team. A pending invite alone should turn the menu lines
  yellow without a dot. A message in the current team should not add a dot.
- [ ] On a home-indicator iPhone, open the installed chat and focus Message. With the
  keyboard raised, leave only the composer’s 12px padding above the keyboard toolbar.
  Dismiss it while keeping focus, then rotate and repeat. The home indicator must
  stay clear when the keyboard is down; pinch zoom must release keyboard sizing.
- [ ] After worker activation, go offline and reload /chat. Expect an offline screen,
  not account navigation or stored history. Restore connectivity and verify recovery.
  Repeat while composing in a room; check disabled sends, unsent text, missed messages
  and no duplicates. Sign out and check session drafts are removed.
- [ ] Keep two normal chat tabs open across a second build. Return to the foreground.
  Neither should prompt or reload automatically. Verify the next manual refresh uses
  the new build and the other tab keeps its draft.
- [ ] With only the installed app open, deploy another build. Defer the update, then
  reload on request after returning to the foreground. Verify the text draft survives.
  Check Cache Storage for only the new static shell; test a failed
  install with a mismatched asset and verify the previous shell remains usable.

## Move from account.maxplayer.ai to app.maxplayer.ai

1. Deploy the same web/account project on both hosts. Attach app.maxplayer.ai in Vercel,
   use its requested DNS record and check TLS and project ownership before enabling access.
   Keep the old host under our control. Never redirect its root, /account or /chat wholesale.
2. Deploy registration with both exact HTTPS origins (check any corsAllowedOrigins override).
   From each origin check OPTIONS on /account/status (GET), /account/link/request,
   /account/link/confirm and /account/team/join (POST), requesting authorization,content-type.
   Require the matching Access-Control-Allow-Origin, not just a 200. Check www gets none.
3. With a disposable linked account, visit app.maxplayer.ai and choose Sign in. Open
   https://account.maxplayer.ai/account#backup in a separate tab in the original browser profile. Compare the public key,
   import the file in the app tab, and compare My account again. Check the old site still
   works. Repeat with a Nostr extension. Do not upload backups or include them in reports.
4. Test fresh signup, returning / → /chat, /account, team links, both hosts' /#join=
   links, sending, attachments, same-origin invite creation and private job rewrites.
   Finish existing expert sessions on the old host; local history such as read markers
   does not move. Install the new PWA separately and run the installation checks above.
5. Only after verification switch public links (including www's join-link helper), CLI
   help, skill copy and docs, and add the old-site notice. Keep old links and recovery
   working. For rollback switch public links back; keep both origins and registration
   active so users with keys only on the new host can still sign in and export them.

## Chat Web Push pilot (opt-in only)

- [ ] The default build and a build with a disabled relay have no enable
  control. Build with `WEB_CHAT_PUSH=1` and an enabled fixed-origin relay.
  Update from an older worker with a draft open; keep the draft, reload
  when ready and confirm permission is requested only from Enable.
- [ ] On iPhone Home Screen, Android Chrome, Chromium desktop, Firefox and
  Safari, close all windows and lock the device. From a second account send
  a mention, reply, all-messages post and muted control. Record provider
  acceptance separately from device receipt, inspect generic copy, tap into
  the correct team, and check unread indicators and existing drafts.
- [ ] Check focus suppression with two tabs and two devices. Scroll away and
  verify alerts resume. Sign out offline, switch accounts and reconnect;
  old alerts must not open the previous account’s messages. Disable rollout
  and verify existing devices can still revoke.
