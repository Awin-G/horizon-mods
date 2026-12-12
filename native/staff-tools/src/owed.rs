//! `owed.json`: the journal of `/invsee` moves between two regions (`txlog.rs`) and, in it, the stacks owed to
//! players.
//!
//! A move between two regions is a take where the stack is and a give where it goes. It is written here, to the
//! disk, before anything is taken, and again when it is decided (delivered to its destination, or sent back to its
//! source); a stack the destination can't take, or whose owner is not on, stays here, whole (every component), and
//! is handed over the next time its owner is on with room (`moves::deliver_for`). An entry leaves the file only once
//! a saved player file shows the stack in the inventory, or after it was handed over and the file says so; a restart
//! reads the players' marks (`txlog.rs`) to know which of those happened, so no stack is delivered twice because a
//! write failed, or lost because a save did not happen.
//!
//! The first version of this file listed bare entries; they are read as paid parcels owed from nowhere.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::store;
use crate::txlog::{Item, Journal, Parcel, Place, State, Tx};

/// One stack owed to a player, as the first version of this file kept it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    /// The owner, as a UUID string.
    pub owner: String,
    /// Which of their inventories it goes back to: `player` or `ender`.
    pub kind: String,
    /// The stack as the game saves it (hex of its network NBT), so it comes back with every component.
    pub saved: String,
    pub item: String,
    pub count: u32,
    pub why: String,
    pub at: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct File {
    /// The first version's entries, read once and written back empty.
    owed: Vec<Entry>,
    journal: Option<serde_json::Value>,
}

/// The journal, in `owed.json`.
#[derive(Debug)]
pub struct Owed {
    path: PathBuf,
    journal: Journal,
    /// First-version entries that could not be made into parcels (no owner that can be read): written back as
    /// they are, never dropped.
    legacy: Vec<Entry>,
}

/// What a parcel is waiting for, with the move it belongs to.
#[cfg(test)]
pub type Open = (String, State, Parcel);

impl Owed {
    /// Reads the file; a damaged one is set aside (`read_json_or_salvage`) and nothing in it is lost silently.
    pub fn open(dir: &Path) -> Self {
        let path = dir.join("owed.json");
        let file: File =
            store::read_json_or_salvage(&path, |_| File::default()).unwrap_or_else(|e| {
                eprintln!("[staff-tools] !! owed stacks can't be read: {e}");
                File::default()
            });
        let (journal, problem) = Journal::open(file.journal.as_ref());
        if let Some(problem) = problem {
            eprintln!("[staff-tools] !! {problem}");
        }
        let mut owed = Self {
            path,
            journal,
            legacy: Vec::new(),
        };
        if !file.owed.is_empty() {
            for (i, entry) in file.owed.into_iter().enumerate() {
                match migrated(i, &entry) {
                    Some(tx) if owed.journal.begin(tx.clone()).is_ok() => {
                        owed.journal.decide(&tx.id, State::Paid);
                    }
                    _ => {
                        eprintln!(
                            "[staff-tools] !! an owed {} x{} can't be made a parcel yet, it stays in owed.json",
                            entry.item, entry.count
                        );
                        owed.legacy.push(entry);
                    }
                }
            }
            // Written in the new form at once; if that fails the old file is as it was and is read again.
            if let Err(e) = owed.write() {
                eprintln!("[staff-tools] !! owed.json: {e}");
            }
        }
        owed
    }

    /// The journal as it is now, to the disk (atomically, flushed).
    fn write(&mut self) -> Result<(), String> {
        let file = File {
            owed: self.legacy.clone(),
            journal: Some(self.journal.value()),
        };
        self.journal.take_dirty();
        store::write_json(&self.path, &file)
    }

    /// Writes a move down as planned, before anything is taken. Refused when it can't be written.
    pub fn begin(&mut self, tx: Tx) -> Result<(), String> {
        let id = tx.id.clone();
        self.journal.begin(tx)?;
        self.write().inspect_err(|_| self.journal.forget(&id))
    }

    /// The move is decided: its parcels go to their destination. Written to the disk before this returns; a write
    /// that fails takes the decision back.
    pub fn pay(&mut self, id: &str) -> Result<(), String> {
        if !self.journal.decide(id, State::Paid) {
            return Err("the move was already decided".into());
        }
        self.write().inspect_err(|_| self.journal.undecide(id))
    }

    /// The move is decided the other way: its parcels go back. `never_out` are parcels that never left.
    pub fn abort(&mut self, id: &str, never_out: &[String]) -> Result<(), String> {
        if self.journal.decide(id, State::Aborted) {
            for pid in never_out {
                self.journal.done(id, pid, "never-out");
            }
        }
        self.write()
    }

    /// A paid move's destination refused it (nothing was delivered): it goes back to its source.
    pub fn retreat(&mut self, id: &str) -> Result<(), String> {
        self.journal.retreat(id);
        self.write()
    }

    /// The move and its parcel as they are now.
    pub fn parcel(&self, tx: &str, parcel: &str) -> Option<(State, Parcel)> {
        self.journal
            .parcel(tx, parcel)
            .map(|(t, p)| (t.state, p.clone()))
    }

    /// A parcel ended (`how`).
    pub fn done(&mut self, tx: &str, parcel: &str, how: &str) -> Result<(), String> {
        if self.journal.done(tx, parcel, how) {
            self.journal.sweep();
            return self.write();
        }
        Ok(())
    }

    /// A parcel is held back for a reason the staff can read in the file.
    pub fn note(&mut self, tx: &str, parcel: &str, note: &str) {
        self.journal.note(tx, parcel, note);
        if let Err(e) = self.write() {
            eprintln!("[staff-tools] !! owed.json: {e}");
        }
    }

    /// A recovery began taking a parcel out of a saved file.
    pub fn retaking(&mut self, tx: &str, parcel: &str) -> Result<(), String> {
        self.journal.retaking(tx, parcel);
        self.write()
    }

    /// A parcel is owed to `to` from nowhere (what its source's file lacked): it waits here for them.
    pub fn owe(&mut self, tx: &str, parcel: &str, to: Place) -> Result<(), String> {
        self.journal.owe(tx, parcel, to);
        self.write()
    }

    /// Drops the moves whose every parcel has ended.
    #[cfg(test)]
    pub fn sweep(&mut self) {
        if self.journal.sweep() > 0
            && let Err(e) = self.write()
        {
            eprintln!("[staff-tools] !! owed.json: {e}");
        }
    }

    /// Every move in the journal.
    pub fn txs(&self) -> Vec<Tx> {
        self.journal.txs.clone()
    }

    /// Whether anything is in the journal.
    pub fn has_any(&self) -> bool {
        !self.journal.txs.is_empty()
    }

    /// Every parcel id listed (the marks of any other are garbage).
    pub fn listed(&self) -> HashSet<String> {
        self.journal
            .txs
            .iter()
            .flat_map(|t| t.parcels.iter().map(|p| p.id.clone()))
            .collect()
    }

    /// The moves a player is part of that have something still to do, with the parcels of theirs.
    #[cfg(test)]
    pub fn open_for(&self, uuid: u128) -> Vec<Open> {
        self.journal
            .open_for(uuid)
            .into_iter()
            .map(|(t, p)| (t.id.clone(), t.state, p.clone()))
            .collect()
    }

    /// The players something is to be delivered to: where each open parcel goes now.
    #[cfg(test)]
    pub fn owners(&self) -> Vec<u128> {
        let mut owners: Vec<u128> = self
            .journal
            .txs
            .iter()
            .flat_map(|t| {
                t.parcels
                    .iter()
                    .filter(|p| p.done.is_none())
                    .filter_map(|p| match t.state {
                        State::Paid => p.to.id(),
                        State::Aborted => p.from.as_ref().and_then(Place::id),
                        State::Planned => None,
                    })
            })
            .collect();
        owners.sort_unstable();
        owners.dedup();
        owners
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.journal.txs.len()
    }
}

/// A first-version entry as a paid parcel owed from nowhere to its owner.
fn migrated(i: usize, entry: &Entry) -> Option<Tx> {
    let owner = store::parse_uuid(&entry.owner)?;
    let id = format!("legacy-{:x}-{i}", entry.at);
    Some(Tx {
        id: id.clone(),
        state: State::Planned,
        parcels: vec![Parcel {
            id: format!("{id}.0"),
            from: None,
            to: Place::new(
                owner,
                if entry.kind == "ender" {
                    "ender"
                } else {
                    "player"
                },
            ),
            items: vec![Item {
                slot: None,
                data: entry.saved.clone(),
                item: entry.item.clone(),
                count: entry.count,
            }],
            done: None,
            retaking: false,
            note: entry.why.clone(),
        }],
        at: entry.at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u128 = 0xa;

    fn tx(id: &str, from: u128, to: u128) -> Tx {
        Tx {
            id: id.into(),
            state: State::Planned,
            parcels: vec![Parcel {
                id: format!("{id}.0"),
                from: Some(Place::new(from, "player")),
                to: Place::new(to, "ender"),
                items: vec![Item {
                    slot: Some(3),
                    data: "0a0b".into(),
                    item: "minecraft:diamond".into(),
                    count: 3,
                }],
                done: None,
                retaking: false,
                note: String::new(),
            }],
            at: 7,
        }
    }

    #[test]
    fn a_move_survives_a_restart_in_the_state_it_was_decided_in_until_its_parcel_ends() {
        let dir = store::scratch("owed-restart");
        let mut owed = Owed::open(&dir);
        owed.begin(tx("t1", 1, A)).expect("written");
        assert_eq!(
            Owed::open(&dir).open_for(A).len(),
            1,
            "planned moves are kept too"
        );
        owed.pay("t1").expect("written");
        assert_eq!(owed.pay("t1"), Err("the move was already decided".into()));

        // A restart: only the file is left.
        let mut again = Owed::open(&dir);
        let open = again.open_for(A);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].1, State::Paid);
        assert_eq!(open[0].2.items[0].data, "0a0b", "the stack is kept whole");
        assert_eq!(again.owners(), [A], "owed to the destination once paid");

        // A parcel ended is gone for good, and its move with it.
        again.done("t1", "t1.0", "confirmed").expect("written");
        assert_eq!(Owed::open(&dir).len(), 0);
    }

    #[test]
    fn an_aborted_move_goes_back_to_its_source_and_a_refused_one_retreats() {
        let dir = store::scratch("owed-abort");
        let mut owed = Owed::open(&dir);
        owed.begin(tx("t1", 1, A)).expect("written");
        owed.abort("t1", &[]).expect("written");
        assert_eq!(owed.owners(), [1], "back to where it came from");

        owed.begin(tx("t2", 2, A)).expect("written");
        owed.pay("t2").expect("written");
        owed.retreat("t2").expect("written");
        assert_eq!(Owed::open(&dir).owners(), [1, 2]);

        // A parcel that never left is ended with the abort.
        owed.begin(tx("t3", 3, A)).expect("written");
        owed.abort("t3", &["t3.0".to_owned()]).expect("written");
        owed.sweep();
        assert!(
            owed.parcel("t3", "t3.0").is_none(),
            "nothing left to do for it"
        );
    }

    #[test]
    fn a_write_that_fails_is_not_taken_for_a_decision() {
        let dir = store::scratch("owed-failing");
        let mut owed = Owed::open(&dir);
        owed.begin(tx("t1", 1, A)).expect("written");
        // The folder becomes a file: nothing can be written there.
        std::fs::remove_dir_all(&dir).expect("removed");
        std::fs::write(&dir, b"in the way").expect("written");
        assert!(owed.pay("t1").is_err());
        assert_eq!(
            owed.parcel("t1", "t1.0").map(|(s, _)| s),
            Some(State::Planned),
            "a payment that isn't on the disk didn't happen"
        );
        assert!(owed.begin(tx("t2", 1, A)).is_err());
        assert!(
            owed.parcel("t2", "t2.0").is_none(),
            "nor did a move that was not written down"
        );
    }

    #[test]
    fn the_first_versions_entries_are_read_as_paid_parcels_owed_from_nowhere() {
        let dir = store::scratch("owed-legacy");
        let owner = store::uuid_string(A);
        std::fs::write(
            dir.join("owed.json"),
            serde_json::json!({ "owed": [
                { "owner": owner, "kind": "ender", "saved": "0a0b", "item": "minecraft:diamond", "count": 3, "why": "they left", "at": 7 },
                { "owner": "not a uuid", "saved": "0c", "item": "x", "count": 1 }
            ] })
            .to_string(),
        )
        .expect("written");
        let owed = Owed::open(&dir);
        let open = owed.open_for(A);
        assert_eq!(open.len(), 1);
        let (_, state, parcel) = &open[0];
        assert_eq!((*state, parcel.from.clone()), (State::Paid, None));
        assert_eq!(parcel.to.kind, "ender");
        assert_eq!(parcel.items[0].data, "0a0b");
        // Written in the new form: a second reading finds the same parcel, once.
        let again = Owed::open(&dir);
        assert_eq!(again.open_for(A).len(), 1);
        assert_eq!(again.len(), 1);
    }

    #[test]
    fn a_damaged_file_is_set_aside_not_overwritten_silently() {
        let dir = store::scratch("owed-damaged");
        std::fs::write(dir.join("owed.json"), b"{ not json").expect("written");
        let mut owed = Owed::open(&dir);
        assert_eq!(owed.len(), 0);
        assert!(
            dir.join("owed.json.broken").exists(),
            "the damaged copy is kept"
        );
        owed.begin(tx("t1", 1, A)).expect("written");
        assert_eq!(Owed::open(&dir).len(), 1);
    }
}
