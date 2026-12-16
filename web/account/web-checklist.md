# Maxplayer Chat installation checks

Use a test identity and an HTTPS deployment serving the unmodified build. Run on Android
Chrome, iPhone Safari, desktop Chrome and Edge, and macOS Safari. Record OS/browser versions.

- [ ] Open chat in a normal tab. Check team navigation, recent-team fallback, explicit
  team links and My account → Open chat. Back up the test key before installation.
- [ ] From Teams → Install app check backup guidance, dismissal and installation.
  On iPhone compare the Share and Add to Home Screen illustration with Safari.
  Check the launcher icon, standalone chrome and absence of install prompts in-app.
- [ ] Start with and without existing storage. If prompted, choose Sign in and import
  the backup. Compare the public account ID. No replacement key should appear.
- [ ] Select a less recent team, close and relaunch. Open a different team link.
  Check the picker, back navigation via account links, landscape safe areas, keyboard,
  scrolling and sending. Pending invites should never open automatically.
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
