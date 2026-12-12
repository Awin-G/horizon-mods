//! A durable record of stacks in flight between two inventories, and the marks in the players' own saves that let
//! a restart tell where each one is. Plain Rust apart from the game, so that what it promises can be tested.
//!
//! **The problem.** A stack that leaves one inventory and enters another (a trade between two regions, a staff
//! member's `/invsee` move) is, in between, in no inventory: only in a closure. The game keeps inventories in
//! memory and writes them when it saves (the autosave, a player leaving, the world closing), asynchronously, so a
//! killed process or a region the watchdog let go (its players are disconnected *unsaved*) comes back with
//! inventories as of some earlier save, while the mod's own files may be newer. After that, "the stack left A" is
//! true in one place and false in the other, and replaying a step blindly either loses the stack or copies it.
//!
//! **The marks.** Each change to an inventory that belongs to a move is written together with a mark in the same
//! player's persistent data (`NeoForgeData.PlayerPersisted.<ns>.<parcel id>`, a byte of [`OUT`] and [`IN`]): one
//! task, one transaction, so one save. A player's saved file therefore holds the mark exactly when it holds the
//! change, and a restart reads from the file what the file holds, with no guess. (`PlayerPersisted` is the part of
//! the compound a death respawn keeps.)
//!
//! * [`OUT`]: the parcel's stacks are out of this player's inventory (taken for the move).
//! * [`IN`]: the parcel's stacks are in this player's inventory (delivered, or given back).
//!
//! **The journal.** The move itself (who, what, whether it was paid) is a [`Tx`] in the [`Journal`], written
//! before the first inventory is touched, again when the move is decided ([`State::Paid`] or
//! [`State::Aborted`]), and when a parcel ends in a file the mod keeps (`done`). The caller writes it where the
//! money and the mail are, so that those and the journal reach the disk in one write. A [`Tx`] is dropped only
//! when every parcel is `done`: delivered to a mail or list on disk, or seen in a player's saved file.
//!
//! **Recovery** compares the two: the journal says what was decided, the marks in the files say what happened to
//! the inventories ([`plan_startup`]). Nothing is replayed unless the mark shows it did not happen.

use std::collections::BTreeMap;

use mod_api::{Compound, Tag};
use serde::{Deserialize, Serialize};

/// The parcel's stacks are out of this player's inventory.
pub const OUT: u8 = 1;
/// The parcel's stacks are in this player's inventory.
pub const IN: u8 = 2;

/// The sub-compound of the mods' compound a death respawn carries over.
const PERSISTED: &str = "PlayerPersisted";
/// Where the mods' compound is in a player's saved file.
const FILE_KEY: &str = "NeoForgeData";

/// A UUID as the journal writes it (JSON has no 128-bit numbers).
pub fn uuid_hex(uuid: u128) -> String {
    format!("{uuid:032x}")
}

/// The UUID [`uuid_hex`] wrote.
pub fn parse_hex(text: &str) -> Option<u128> {
    (text.len() == 32)
        .then(|| u128::from_str_radix(text, 16).ok())
        .flatten()
}

/// The key type of a [`Compound`], which the mod API does not export under a name.
trait Keyed {
    type K;
}

impl<K, V> Keyed for BTreeMap<K, V> {
    type K = K;
}

type Key = <Compound as Keyed>::K;

fn key(text: &str) -> Key {
    text.into()
}

fn name_of(key: &Key) -> String {
    String::from_utf16_lossy(&key.0)
}

fn nested<'a>(data: &'a Compound, path: &[&str]) -> Option<&'a Compound> {
    let mut at = data;
    for step in path {
        match at.get(&key(step)) {
            Some(Tag::Compound(inner)) => at = inner,
            _ => return None,
        }
    }
    Some(at)
}

fn flag_of(tag: Option<&Tag>) -> u8 {
    match tag {
        Some(Tag::Byte(b)) => *b as u8,
        _ => 0,
    }
}

/// The compound at `name` in `parent`, made (or made a compound) when it isn't one.
fn child<'a>(parent: &'a mut Compound, name: &str) -> &'a mut Compound {
    let slot = parent
        .entry(key(name))
        .or_insert_with(|| Tag::Compound(Compound::new()));
    if !matches!(slot, Tag::Compound(_)) {
        *slot = Tag::Compound(Compound::new());
    }
    match slot {
        Tag::Compound(inner) => inner,
        _ => unreachable!("made a compound above"),
    }
}

/// The marks on `parcel` in a player's persistent data (what `PlayerRef::persistent_data` reads), a mix of
/// [`OUT`] and [`IN`]; 0 when there is none.
pub fn flags_in(data: &Compound, ns: &str, parcel: &str) -> u8 {
    nested(data, &[PERSISTED, ns]).map_or(0, |ours| flag_of(ours.get(&key(parcel))))
}

/// [`flags_in`] for a player's whole saved file (`offline_player_data`).
pub fn flags_in_file(file: &Compound, ns: &str, parcel: &str) -> u8 {
    nested(file, &[FILE_KEY]).map_or(0, |data| flags_in(data, ns, parcel))
}

/// Every parcel marked in a player's saved file, with its marks.
#[cfg(test)]
pub fn marks_in_file(file: &Compound, ns: &str) -> BTreeMap<String, u8> {
    nested(file, &[FILE_KEY, PERSISTED, ns])
        .map(|ours| {
            ours.iter()
                .map(|(k, v)| (name_of(k), flag_of(Some(v))))
                .collect()
        })
        .unwrap_or_default()
}

/// `data` with `flag` added to the marks on `parcel`: the compound to give back to `set_persistent_data`, every
/// other key (other mods', other parcels') as it was.
pub fn with_flag(data: &Compound, ns: &str, parcel: &str, flag: u8) -> Compound {
    let mut data = data.clone();
    let ours = child(child(&mut data, PERSISTED), ns);
    let old = flag_of(ours.get(&key(parcel)));
    ours.insert(key(parcel), Tag::Byte((old | flag) as i8));
    data
}

/// `data` without `flag` on `parcel`'s mark: the change of a mark whose inventory change was refused, undone.
#[allow(dead_code)]
pub fn without_flag(data: &Compound, ns: &str, parcel: &str, flag: u8) -> Compound {
    let mut data = data.clone();
    let ours = child(child(&mut data, PERSISTED), ns);
    let left = flag_of(ours.get(&key(parcel))) & !flag;
    if left == 0 {
        ours.remove(&key(parcel));
    } else {
        ours.insert(key(parcel), Tag::Byte(left as i8));
    }
    data
}

/// `data` without the marks of the parcels `keep` refuses, or None when there were none to take away. Marks of a
/// move that is over are garbage: a restart never looks at them (the journal no longer lists the move).
pub fn without_stale(data: &Compound, ns: &str, keep: impl Fn(&str) -> bool) -> Option<Compound> {
    let ours = nested(data, &[PERSISTED, ns])?;
    let stale: Vec<Key> = ours
        .keys()
        .filter(|k| !keep(&name_of(k)))
        .cloned()
        .collect();
    if stale.is_empty() {
        return None;
    }
    let mut data = data.clone();
    let persisted = child(&mut data, PERSISTED);
    let ours = child(persisted, ns);
    for k in &stale {
        ours.remove(k);
    }
    if ours.is_empty() {
        persisted.remove(&key(ns));
    }
    if persisted.is_empty() {
        data.remove(&key(PERSISTED));
    }
    Some(data)
}

/// A place in a player: their main inventory (`player`) or their ender chest (`ender`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// [`uuid_hex`].
    pub uuid: String,
    #[serde(default)]
    pub kind: String,
}

impl Place {
    pub fn new(uuid: u128, kind: &str) -> Self {
        Self {
            uuid: uuid_hex(uuid),
            kind: kind.to_owned(),
        }
    }

    pub fn id(&self) -> Option<u128> {
        parse_hex(&self.uuid)
    }
}

/// One stack of a parcel, whole: the game's own saved form of it (hex of its network NBT, every component), the
/// slot it left, and what it is for the log and the player's line.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Item {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<u32>,
    pub data: String,
    pub item: String,
    pub count: u32,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Stacks in flight from one place to another.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Parcel {
    /// Unique, and the name of its marks.
    pub id: String,
    /// Where it was taken from (None: it is owed to someone and was taken from nowhere).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Place>,
    /// Where the move takes it, once paid.
    pub to: Place,
    pub items: Vec<Item>,
    /// How it ended in a file the mod keeps (`mailed`, `owed`) or was seen in saved files (`confirmed`,
    /// `never-out`), when it did. A parcel with no end is still being looked after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<String>,
    /// A recovery began taking this parcel out of a saved file: a stack missing from its slot is then taken.
    #[serde(default, skip_serializing_if = "is_false")]
    pub retaking: bool,
    /// Mail has the destination copy. The source may still need its withdrawal saved.
    #[serde(default, skip_serializing_if = "is_false")]
    pub mailed: bool,
    /// Why it is still not delivered, when something kept it back (for the staff to read in the file).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Written before any inventory is touched. Whoever finds one after a restart voids it.
    Planned,
    /// Decided: the parcels go to their `to`.
    Paid,
    /// Decided: the parcels go back to their `from`.
    Aborted,
}

/// A move of one or more parcels: a trade, an `/invsee` move.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tx {
    pub id: String,
    pub state: State,
    pub parcels: Vec<Parcel>,
    #[serde(default)]
    pub at: i64,
}

impl Tx {
    /// Whether every parcel has ended.
    fn closed(&self) -> bool {
        self.state != State::Planned && self.parcels.iter().all(|p| p.done.is_some())
    }
}

/// The moves with something still in flight, in the order they were made.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Journal {
    pub txs: Vec<Tx>,
    /// What was in the file when it could not be understood: kept as it is and written back as it is, and no new
    /// move begins (nothing could be recovered from a journal that is not read).
    #[serde(skip)]
    unread: Option<serde_json::Value>,
    #[serde(skip)]
    dirty: bool,
}

impl Journal {
    /// The journal as a file or an `ext` part keeps it (`None`: nothing yet). A damaged one is kept whole, and
    /// the error says so.
    pub fn open(stored: Option<&serde_json::Value>) -> (Self, Option<String>) {
        let Some(value) = stored else {
            return (Self::default(), None);
        };
        match serde_json::from_value::<Journal>(value.clone()) {
            Ok(journal) => (journal, None),
            Err(e) => (
                Self {
                    unread: Some(value.clone()),
                    ..Self::default()
                },
                Some(format!(
                    "the journal of moves can't be read, none begins: {e}"
                )),
            ),
        }
    }

    /// What to write. An unreadable journal is written back untouched.
    pub fn value(&self) -> serde_json::Value {
        match &self.unread {
            Some(raw) => raw.clone(),
            None => serde_json::to_value(self).unwrap_or_default(),
        }
    }

    /// Whether something changed since the last [`Self::value`] was written; clears the flag.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.txs.is_empty() && self.unread.is_none()
    }

    /// Writes a move down, as [`State::Planned`] (the caller makes it durable before it touches an inventory).
    pub fn begin(&mut self, tx: Tx) -> Result<(), String> {
        if self.unread.is_some() {
            return Err("the journal of moves can't be read".into());
        }
        if self.txs.iter().any(|t| t.id == tx.id) {
            return Err("that move is already in the journal".into());
        }
        self.txs.push(Tx {
            state: State::Planned,
            ..tx
        });
        self.dirty = true;
        Ok(())
    }

    pub fn tx(&self, id: &str) -> Option<&Tx> {
        self.txs.iter().find(|t| t.id == id)
    }

    pub fn parcel(&self, tx: &str, parcel: &str) -> Option<(&Tx, &Parcel)> {
        let tx = self.tx(tx)?;
        let p = tx.parcels.iter().find(|p| p.id == parcel)?;
        Some((tx, p))
    }

    /// Takes back a move whose first write never reached the disk: nothing was touched.
    pub fn forget(&mut self, id: &str) {
        let before = self.txs.len();
        self.txs
            .retain(|t| !(t.id == id && t.state == State::Planned));
        self.dirty |= self.txs.len() != before;
    }

    /// Takes back the decision of a move whose write failed (the payment is undone with it).
    pub fn undecide(&mut self, id: &str) {
        if let Some(tx) = self.txs.iter_mut().find(|t| t.id == id) {
            tx.state = State::Planned;
            self.dirty = true;
        }
    }

    /// A paid move whose delivery was refused with nothing delivered goes back where it came from instead: the
    /// caller knows no mark of delivery was made. (Staff-tools only: the SMP's paid trades are mailed.)
    #[allow(dead_code)]
    pub fn retreat(&mut self, id: &str) -> bool {
        match self.txs.iter_mut().find(|t| t.id == id) {
            Some(tx) if tx.state == State::Paid => {
                tx.state = State::Aborted;
                self.dirty = true;
                true
            }
            _ => false,
        }
    }

    /// The stacks of a parcel are owed to `to`, taken from nowhere: they wait in the journal until `to` is on
    /// with room. Only use this for paid trades, since the decision applies to both parcels.
    pub fn owe(&mut self, tx: &str, parcel: &str, to: Place) {
        if let Some(t) = self.txs.iter_mut().find(|t| t.id == tx)
            && let Some(p) = t.parcels.iter_mut().find(|p| p.id == parcel)
            && p.done.is_none()
        {
            p.from = None;
            p.to = to;
            t.state = State::Paid;
            self.dirty = true;
        }
    }

    /// Decides a move. A decided move is not decided again (a payment that moved the money once is not undone
    /// by a late abort).
    pub fn decide(&mut self, id: &str, state: State) -> bool {
        match self.txs.iter_mut().find(|t| t.id == id) {
            Some(tx) if tx.state == State::Planned && state != State::Planned => {
                tx.state = state;
                self.dirty = true;
                true
            }
            _ => false,
        }
    }

    fn parcel_mut(&mut self, tx: &str, parcel: &str) -> Option<&mut Parcel> {
        self.txs
            .iter_mut()
            .find(|t| t.id == tx)?
            .parcels
            .iter_mut()
            .find(|p| p.id == parcel)
    }

    /// A parcel ended in a file the mod keeps, or was seen in saved files. False when it had ended already.
    pub fn done(&mut self, tx: &str, parcel: &str, how: &str) -> bool {
        match self.parcel_mut(tx, parcel) {
            Some(p) if p.done.is_none() => {
                p.done = Some(how.to_owned());
                self.dirty = true;
                true
            }
            _ => false,
        }
    }

    /// A recovery is taking a parcel's stacks out of a saved file.
    pub fn mark_mailed(&mut self, tx: &str, parcel: &str) {
        if let Some(p) = self.parcel_mut(tx, parcel) {
            p.mailed = true;
            self.dirty = true;
        }
    }

    pub fn retaking(&mut self, tx: &str, parcel: &str) {
        if let Some(p) = self.parcel_mut(tx, parcel)
            && !p.retaking
        {
            p.retaking = true;
            self.dirty = true;
        }
    }

    /// Why a parcel is held back.
    pub fn note(&mut self, tx: &str, parcel: &str, note: &str) {
        if let Some(p) = self.parcel_mut(tx, parcel)
            && p.note != note
        {
            p.note = note.to_owned();
            self.dirty = true;
        }
    }

    /// Drops the moves whose every parcel has ended; how many went.
    pub fn sweep(&mut self) -> usize {
        let before = self.txs.len();
        self.txs.retain(|t| !t.closed());
        let gone = before - self.txs.len();
        if gone > 0 {
            self.dirty = true;
        }
        gone
    }

    /// The moves a player is part of, each with the parcels of theirs that have not ended.
    pub fn open_for(&self, uuid: u128) -> Vec<(&Tx, &Parcel)> {
        let me = uuid_hex(uuid);
        self.txs
            .iter()
            .flat_map(|t| t.parcels.iter().map(move |p| (t, p)))
            .filter(|(_, p)| {
                p.done.is_none()
                    && (p.to.uuid == me || p.from.as_ref().is_some_and(|f| f.uuid == me))
            })
            .collect()
    }
}

/// What a restart does with one parcel, from the journal and the marks in the players' saved files (nobody is
/// on and no save is pending: the files are the truth).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// Take the stacks out of the source's saved file first: the move was paid, and the file still holds them.
    pub take: bool,
    /// Then keep them for this place, in a file the mod keeps (the mail, the owed list).
    pub keep_for: Option<Place>,
    /// The parcel needs nothing more (`confirmed`: both marks are in; `never-out`: it never left).
    pub done: Option<&'static str>,
}

/// The plan for `parcel` of a move in `state`, with the marks of its source and of its destination as their saved
/// files hold them (`from` is 0 when it has no source). [`State::Planned`] counts as [`State::Aborted`]: nothing
/// was paid, so everything goes home.
pub fn plan_startup(state: State, parcel: &Parcel, from: u8, to: u8) -> Plan {
    match state {
        State::Paid => {
            // The source's file still holds the stacks when its mark is missing (the take was never saved).
            let take = parcel.from.is_some() && from & OUT == 0;
            // In the destination's file: that copy stays. Otherwise they are kept for the destination.
            Plan {
                take,
                keep_for: (to & IN == 0).then(|| parcel.to.clone()),
                done: (to & IN != 0).then_some("confirmed"),
            }
        }
        State::Aborted | State::Planned => match &parcel.from {
            // Nothing left it.
            None => Plan {
                take: false,
                keep_for: None,
                done: Some("never-out"),
            },
            Some(_) if from & IN != 0 => Plan {
                take: false,
                keep_for: None,
                done: Some("confirmed"),
            },
            Some(home) if from & OUT != 0 => Plan {
                take: false,
                keep_for: Some(home.clone()),
                done: None,
            },
            Some(_) => Plan {
                take: false,
                keep_for: None,
                done: Some("never-out"),
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(slot: u32, data: &str) -> Item {
        Item {
            slot: Some(slot),
            data: data.into(),
            item: "minecraft:stone".into(),
            count: 3,
        }
    }

    fn parcel(id: &str, from: Option<u128>, to: u128) -> Parcel {
        Parcel {
            id: id.into(),
            from: from.map(|u| Place::new(u, "player")),
            to: Place::new(to, "player"),
            items: vec![item(4, "0a0b")],
            done: None,
            retaking: false,
            mailed: false,
            note: String::new(),
        }
    }

    fn tx(id: &str, parcels: Vec<Parcel>) -> Tx {
        Tx {
            id: id.into(),
            state: State::Planned,
            parcels,
            at: 5,
        }
    }

    #[test]
    fn marks_are_added_beside_everything_else_and_read_back_from_a_saved_file() {
        let mut data = Compound::new();
        data.insert(key("OtherMod"), Tag::Int(7));
        let mut persisted = Compound::new();
        persisted.insert(key("Theirs"), Tag::Byte(1));
        data.insert(key(PERSISTED), Tag::Compound(persisted));

        let data = with_flag(&data, "smp_tx", "t1.0", OUT);
        let data = with_flag(&data, "smp_tx", "t1.0", IN);
        let data = with_flag(&data, "smp_tx", "t1.1", OUT);
        assert_eq!(flags_in(&data, "smp_tx", "t1.0"), OUT | IN);
        assert_eq!(flags_in(&data, "smp_tx", "t1.1"), OUT);
        assert_eq!(flags_in(&data, "smp_tx", "nope"), 0);
        assert_eq!(
            flags_in(&data, "staff_tx", "t1.0"),
            0,
            "another mod's marks are its own"
        );
        assert_eq!(data.get(&key("OtherMod")), Some(&Tag::Int(7)));
        assert_eq!(
            nested(&data, &[PERSISTED]).and_then(|p| p.get(&key("Theirs"))),
            Some(&Tag::Byte(1))
        );

        // A saved file holds the mods' compound under `NeoForgeData`.
        let mut file = Compound::new();
        file.insert(key("Inventory"), Tag::List(Vec::new()));
        file.insert(key(FILE_KEY), Tag::Compound(data));
        assert_eq!(flags_in_file(&file, "smp_tx", "t1.0"), OUT | IN);
        assert_eq!(
            marks_in_file(&file, "smp_tx"),
            BTreeMap::from([("t1.0".to_owned(), OUT | IN), ("t1.1".to_owned(), OUT)])
        );
        assert_eq!(flags_in_file(&Compound::new(), "smp_tx", "t1.0"), 0);
    }

    #[test]
    fn stale_marks_go_and_nothing_else_does() {
        let mut data = Compound::new();
        data.insert(key("OtherMod"), Tag::Int(7));
        let data = with_flag(&data, "smp_tx", "live.0", OUT);
        let data = with_flag(&data, "smp_tx", "old.0", OUT | IN);
        let data = with_flag(&data, "staff_tx", "old.0", IN);
        assert_eq!(
            without_stale(&data, "smp_tx", |_| true),
            None,
            "nothing stale"
        );
        let cleaned = without_stale(&data, "smp_tx", |p| p == "live.0").expect("one is stale");
        assert_eq!(flags_in(&cleaned, "smp_tx", "live.0"), OUT);
        assert_eq!(flags_in(&cleaned, "smp_tx", "old.0"), 0);
        assert_eq!(
            flags_in(&cleaned, "staff_tx", "old.0"),
            IN,
            "the other mod's marks stay"
        );
        assert_eq!(cleaned.get(&key("OtherMod")), Some(&Tag::Int(7)));
        // The last mark of the last mod takes its compounds with it.
        let cleaned = without_stale(&cleaned, "smp_tx", |_| false).expect("stale");
        let cleaned = without_stale(&cleaned, "staff_tx", |_| false).expect("stale");
        assert_eq!(
            cleaned.keys().map(name_of).collect::<Vec<_>>(),
            ["OtherMod"]
        );
    }

    #[test]
    fn a_journal_keeps_what_is_in_flight_across_a_restart_and_drops_what_ended() {
        let (a, b) = (0xa, 0xb);
        let mut journal = Journal::default();
        journal
            .begin(tx(
                "t1",
                vec![parcel("t1.0", Some(a), b), parcel("t1.1", Some(b), a)],
            ))
            .expect("begins");
        assert!(journal.take_dirty());
        assert!(!journal.take_dirty(), "the flag clears");
        assert_eq!(
            journal.begin(tx("t1", vec![])),
            Err("that move is already in the journal".into())
        );

        // Written and read back, as the economy keeps it.
        let (again, problem) = Journal::open(Some(&journal.value()));
        assert_eq!((problem, &again), (None, &journal));
        assert_eq!(again.tx("t1").map(|t| t.state), Some(State::Planned));

        assert!(journal.decide("t1", State::Paid));
        assert!(
            !journal.decide("t1", State::Aborted),
            "a decided move stays decided"
        );
        assert_eq!(journal.tx("t1").map(|t| t.state), Some(State::Paid));
        assert_eq!(journal.open_for(a).len(), 2, "both parcels touch A");
        assert!(journal.done("t1", "t1.0", "mailed"));
        assert!(!journal.done("t1", "t1.0", "again"), "ended once");
        assert_eq!(journal.sweep(), 0, "one parcel is still in flight");
        assert!(journal.parcel("t1", "t1.1").is_some());
        assert!(journal.done("t1", "t1.1", "confirmed"));
        assert_eq!(journal.sweep(), 1);
        assert!(journal.parcel("t1", "t1.1").is_none() && journal.is_empty());
    }

    #[test]
    fn a_planned_move_is_never_swept_and_an_unreadable_journal_is_written_back_untouched() {
        let mut journal = Journal::default();
        journal.begin(tx("t", vec![])).expect("begins");
        assert_eq!(journal.sweep(), 0, "decided moves only");

        let raw = serde_json::json!({ "txs": "not a list" });
        let (mut broken, problem) = Journal::open(Some(&raw));
        assert!(problem.is_some());
        assert_eq!(broken.value(), raw, "kept as it was");
        assert!(
            broken.begin(tx("t", vec![])).is_err(),
            "no move begins on a journal nobody can read"
        );
        assert!(!broken.is_empty());
    }

    fn paid(from: u8, to: u8) -> Plan {
        plan_startup(State::Paid, &parcel("p", Some(1), 2), from, to)
    }

    #[test]
    fn a_paid_parcel_is_finished_from_what_the_saved_files_hold() {
        let two = Place::new(2, "player");
        // Out of the source and in the destination: nothing to do.
        assert_eq!(
            paid(OUT, IN),
            Plan {
                take: false,
                keep_for: None,
                done: Some("confirmed")
            }
        );
        // Out of the source, not in the destination: kept for the destination.
        assert_eq!(
            paid(OUT, 0),
            Plan {
                take: false,
                keep_for: Some(two.clone()),
                done: None
            }
        );
        // The source's file still holds the stacks (the take was never saved): they are taken, then kept.
        assert_eq!(
            paid(0, 0),
            Plan {
                take: true,
                keep_for: Some(two),
                done: None
            }
        );
        // The destination's save has them and the source's does not: the source's copy goes.
        assert_eq!(
            paid(0, IN),
            Plan {
                take: true,
                keep_for: None,
                done: Some("confirmed")
            }
        );
        // Owed from nowhere: only the destination matters.
        let owed = plan_startup(State::Paid, &parcel("p", None, 2), 0, 0);
        assert_eq!(
            owed,
            Plan {
                take: false,
                keep_for: Some(Place::new(2, "player")),
                done: None
            }
        );
    }

    #[test]
    fn an_aborted_or_planned_parcel_goes_home_only_if_it_left() {
        let one = Place::new(1, "player");
        for state in [State::Aborted, State::Planned] {
            let plan = |from| plan_startup(state, &parcel("p", Some(1), 2), from, 0);
            assert_eq!(
                plan(0).done,
                Some("never-out"),
                "still in the source's file"
            );
            assert_eq!(plan(0).keep_for, None);
            assert_eq!(
                plan(OUT),
                Plan {
                    take: false,
                    keep_for: Some(one.clone()),
                    done: None
                }
            );
            assert_eq!(
                plan(OUT | IN).done,
                Some("confirmed"),
                "given back and saved"
            );
        }
    }

    // ---- the whole protocol, killed at every point ----

    /// What the game and the mod keep: the live inventories (memory), the saved files (disk, as of each player's
    /// last save), the journal and the mail (disk, written when the mod says), and the money.
    #[derive(Clone, Default)]
    struct World {
        live: [Vec<&'static str>; 2],
        live_marks: [BTreeMap<String, u8>; 2],
        file: [Vec<&'static str>; 2],
        file_marks: [BTreeMap<String, u8>; 2],
        mail: [Vec<&'static str>; 2],
        coins: [i64; 2],
        journal: Journal,
    }

    const P0: &str = "t.0";
    const P1: &str = "t.1";

    impl World {
        fn start() -> Self {
            let mut w = World {
                live: [vec!["x", "keep_a"], vec!["y", "keep_b"]],
                coins: [100, 100],
                ..World::default()
            };
            w.file = w.live.clone();
            w
        }

        fn take(&mut self, who: usize, stack: &'static str, parcel: &str) {
            let at = self.live[who]
                .iter()
                .position(|s| *s == stack)
                .expect("held");
            self.live[who].remove(at);
            *self.live_marks[who].entry(parcel.into()).or_default() |= OUT;
        }

        fn put(&mut self, who: usize, stack: &'static str, parcel: &str) {
            self.live[who].push(stack);
            *self.live_marks[who].entry(parcel.into()).or_default() |= IN;
        }
    }

    /// The steps of a trade, each one atomic (a task, a durable write). `x` is A's offer, `y` B's.
    const STEPS: usize = 6;

    fn step(w: &mut World, n: usize) {
        match n {
            0 => {
                let mut t = tx(
                    "t",
                    vec![parcel(P0, Some(0xa), 0xb), parcel(P1, Some(0xb), 0xa)],
                );
                t.parcels[0].items[0].data = "x".into();
                t.parcels[1].items[0].data = "y".into();
                w.journal.begin(t).expect("begins");
            }
            1 => w.take(0, "x", P0),
            2 => w.take(1, "y", P1),
            3 => {
                // Money and the decision are one write.
                w.coins = [70, 130];
                assert!(w.journal.decide("t", State::Paid));
            }
            4 => w.put(1, "x", P0),
            5 => w.put(0, "y", P1),
            _ => unreachable!(),
        }
    }

    /// A restart after the process was killed after `done` steps, with each player's file as of the step of their
    /// last save (`saved[i]`, None: never since the start): everything in memory is gone, the files and what the
    /// mod wrote are as they were. Then the recovery of `Plan`s.
    fn killed(done: usize, saved: [Option<usize>; 2]) -> World {
        let mut w = World::start();
        type Snapshot = (Vec<&'static str>, BTreeMap<String, u8>);
        let mut files: [Option<Snapshot>; 2] = [None, None];
        for n in 0..done {
            step(&mut w, n);
            for who in 0..2 {
                if saved[who] == Some(n) {
                    files[who] = Some((w.live[who].clone(), w.live_marks[who].clone()));
                }
            }
        }
        // The restart: the journal, the mail and the money are as the mod wrote them; the inventories are the
        // files.
        let start = World::start();
        for who in 0..2 {
            let (inv, marks) = files[who]
                .take()
                .unwrap_or((start.file[who].clone(), start.file_marks[who].clone()));
            w.file[who] = inv.clone();
            w.file_marks[who] = marks.clone();
            w.live[who] = inv;
            w.live_marks[who] = marks;
        }
        recover(&mut w);
        w
    }

    /// `server_started`: every parcel of every move in the journal, from the saved files.
    fn recover(w: &mut World) {
        let txs: Vec<Tx> = w.journal.txs.clone();
        for tx in txs {
            if tx.state == State::Planned {
                w.journal.decide(&tx.id, State::Aborted);
            }
            for p in tx.parcels.iter().filter(|p| p.done.is_none()) {
                let who = |place: &Place| usize::from(place.id() == Some(0xb));
                let from = p
                    .from
                    .as_ref()
                    .map_or(0, |f| flags_of(&w.file_marks[who(f)], &p.id));
                let to = flags_of(&w.file_marks[who(&p.to)], &p.id);
                let plan = plan_startup(tx.state, p, from, to);
                if plan.take {
                    let f = who(p.from.as_ref().expect("a source"));
                    let stack = p.items[0].data.as_str();
                    if let Some(at) = w.file[f].iter().position(|s| *s == stack) {
                        w.file[f].remove(at);
                    }
                }
                if let Some(home) = &plan.keep_for {
                    let stack: &'static str = if p.items[0].data == "x" { "x" } else { "y" };
                    w.mail[who(home)].push(stack);
                    w.journal.done(&tx.id, &p.id, "mailed");
                } else if let Some(how) = plan.done {
                    w.journal.done(&tx.id, &p.id, how);
                }
            }
        }
        w.journal.sweep();
    }

    fn flags_of(marks: &BTreeMap<String, u8>, parcel: &str) -> u8 {
        marks.get(parcel).copied().unwrap_or(0)
    }

    /// Every stack and coin, wherever the restart left it.
    fn holdings(w: &World) -> (Vec<&'static str>, Vec<&'static str>, i64) {
        let mut a: Vec<_> = w.file[0].iter().chain(&w.mail[0]).copied().collect();
        let mut b: Vec<_> = w.file[1].iter().chain(&w.mail[1]).copied().collect();
        a.sort();
        b.sort();
        (a, b, w.coins.iter().sum())
    }

    #[test]
    fn a_trade_killed_at_any_point_with_any_saves_ends_with_each_stack_once_and_the_money_once() {
        // `done` steps ran before the kill; each player was last saved after step `saved[i]` (or never).
        let last = |done: usize| (0..done).map(Some).chain([None]).collect::<Vec<_>>();
        let mut cases = 0;
        for done in 0..=STEPS {
            for sa in last(done) {
                for sb in last(done) {
                    let w = killed(done, [sa, sb]);
                    let paid = done > 3;
                    let (a, b, coins) = holdings(&w);
                    let ctx = format!("killed after {done} steps, saves {sa:?}/{sb:?}");
                    assert_eq!(coins, 200, "money is conserved: {ctx}");
                    assert_eq!(
                        w.coins[0] == 70,
                        paid,
                        "the money moved once, with the decision: {ctx}"
                    );
                    let (want_a, want_b) = if paid {
                        (vec!["keep_a", "y"], vec!["keep_b", "x"])
                    } else {
                        (vec!["keep_a", "x"], vec!["keep_b", "y"])
                    };
                    let mut want_a = want_a;
                    let mut want_b = want_b;
                    want_a.sort();
                    want_b.sort();
                    assert_eq!(
                        (a, b),
                        (want_a, want_b),
                        "each stack once, with its owner: {ctx}"
                    );
                    assert!(w.journal.is_empty(), "nothing is left to recover: {ctx}");
                    cases += 1;
                }
            }
        }
        assert!(cases > 40, "the cases ran: {cases}");
    }
}
