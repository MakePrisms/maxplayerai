//! `inbox --keep` and `inbox --ack` (docs/specs/shipped-team-listener.md §2): a run reads rows
//! without marking them shown, and marks each one when it has finished it, so a run that dies in
//! between loses no message.
//!
//! - The key of a row (`ack`) is the one plain `inbox` stores in [`State::read`]: [`read_key`].
//! - [`State::kept`] holds the keys an earlier `--keep` returned that are not marked yet. A row found
//!   there comes back with `again: true`: an earlier run may have worked on it.
use super::*;

/// Every withheld state [`Home::status`] returns: the words a `<id>:<state>` key may end in.
pub(crate) const WITHHELD_STATES: [&str; 6] = ["pending", "refused", "error", "invalid", "config_error", "invalid_verdict"];

/// The key a row is marked shown under: `<id>` when delivered, `<id>:<state>` when withheld.
pub(crate) fn read_key(s: &Stored, status: &Status) -> String {
    match status {
        Status::Delivered => s.event.id.to_hex(),
        Status::Withheld { state, .. } => format!("{}:{state}", s.event.id),
    }
}

/// What [`Home::ack`] did, in the order given: the keys it marked, and those already marked.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Acked {
    pub acked: Vec<String>,
    pub already: Vec<String>,
}

/// Rows not shown yet, and the ids of all messages looked at (shown ones too).
pub(crate) struct Unshown {
    pub rows: Vec<(Stored, Status)>,
    seen: BTreeSet<String>,
}

impl State {
    /// Drop the kept keys of these messages: their rows are marked now, or are about to be kept
    /// again under the key of their state now.
    pub(crate) fn forget_kept(&mut self, unshown: &Unshown) {
        self.kept.retain(|key| !unshown.seen.contains(key.split(':').next().unwrap_or_default()));
    }
}

impl Home {
    /// Other members' messages not shown yet, oldest first, in the channels in `only` when given.
    pub(crate) fn unshown(&self, state: &State, only: Option<&BTreeSet<String>>) -> Result<Unshown> {
        let me = self.me();
        let mut out = Unshown { rows: vec![], seen: BTreeSet::new() };
        for s in self.stored()? {
            if s.event.pubkey.to_hex() == me || only.is_some_and(|channels| !channels.contains(&s.channel)) {
                continue;
            }
            out.seen.insert(s.event.id.to_hex());
            let status = self.status(state, &s);
            if !state.read.contains(&read_key(&s, &status)) {
                out.rows.push((s, status));
            }
        }
        Ok(out)
    }

    /// The rows [`Home::take_inbox_of`] would return, as [`Home::entries_json`] plus `ack` and
    /// `again`, with nothing marked shown. They are recorded as kept only after `render` has
    /// succeeded: rows no caller received do not come back with `again: true`.
    pub fn keep_inbox_of<T>(
        &self,
        only: Option<&BTreeSet<String>>,
        render: impl FnOnce(serde_json::Value) -> Result<T>,
    ) -> Result<T> {
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let unshown = self.unshown(&state, only)?;
        let keys: Vec<String> = unshown.rows.iter().map(|(s, status)| read_key(s, status)).collect();
        let mut json = self.entries_json(&unshown.rows)?;
        for (row, key) in json.as_array_mut().into_iter().flatten().zip(&keys) {
            row["ack"] = key.as_str().into();
            row["again"] = state.kept.contains(key).into();
        }
        let rendered = render(json)?;
        state.forget_kept(&unshown);
        state.kept.extend(keys);
        self.save(&state)?;
        Ok(rendered)
    }

    /// Mark rows shown by their `ack` keys, without the network. Every key is checked before any is
    /// marked: it names a stored message from someone else, and `<id>` alone is refused while that
    /// message is withheld (its text would never be shown). `<id>:<state>` hides only that notice,
    /// so it is taken even when the state has moved on. A key given twice counts once.
    pub fn ack(&self, keys: &[&str]) -> Result<Acked> {
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let stored: BTreeMap<String, Stored> = self.stored()?.into_iter().map(|s| (s.event.id.to_hex(), s)).collect();
        let me = self.me();
        let (mut result, mut given) = (Acked::default(), BTreeSet::new());
        for key in keys {
            if !given.insert(*key) {
                continue;
            }
            let (id, withheld_as) = match key.split_once(':') {
                Some((id, state)) => (id, Some(state)),
                None => (*key, None),
            };
            let refuse = |why: &str| Err(format!("{}: {why}; nothing was marked", display_text(key)).into());
            if withheld_as.is_some_and(|state| !WITHHELD_STATES.contains(&state)) {
                return refuse("not an ack key (<id>, or <id>:<state> for a withheld message)");
            }
            let Some(s) = stored.get(id).filter(|s| s.event.pubkey.to_hex() != me) else {
                return refuse("no message from another member has this id here");
            };
            if withheld_as.is_none() && let Status::Withheld { state: now, .. } = self.status(&state, s) {
                return refuse(&format!("this message is withheld, so its key is {id}:{now}"));
            }
            if state.read.contains(*key) {
                result.already.push((*key).to_owned());
            } else {
                result.acked.push((*key).to_owned());
            }
        }
        for key in &result.acked {
            state.kept.remove(key);
            state.read.insert(key.clone());
        }
        self.save(&state)?;
        Ok(result)
    }
}
