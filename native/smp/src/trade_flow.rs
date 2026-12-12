//! The swap of a trade whose players are in different regions, written ahead in the journal (`txlog.rs`) so that a
//! kill, or a region the watchdog let go, between two of its steps neither loses a stack nor copies one.
//!
//! No game holds both inventories, so a trade is a series of tasks: A's offer comes out where A is, B's goes out and
//! A's goes in where B is, B's offer goes into A where A is. Every change to an inventory is made together with a
//! mark in that player's save (`Game::native_take_offer`, `native_put_stacks`), and the journal (kept in
//! `economy.json`, next to the balances and the mail, so one write moves all three) says what was decided:
//!
//! 1. [`begin`]: the trade is written down as `Planned`, to the disk, before any inventory is touched.
//! 2. [`take_a`], [`take_b`]: each offer comes out where its player is.
//! 3. [`pay_trade`]: the money moves and the journal says `Paid`, in one write that reaches the disk before the
//!    first stack is delivered. From here the trade is made: every parcel goes to its new owner.
//!    Anything refused before this is [`abort`]ed: every parcel goes back where it came from.
//! 4. [`settle_parcel`] delivers one parcel to the player it goes to: into their inventory where they are, else into
//!    their auction-house mail, written with the journal. It is idempotent (the player's own marks and the
//!    journal say whether it was done), so it is also what recovery runs: when a player joins ([`joined`]), and
//!    when the world opens ([`recover`], from the saved files, with nobody on).
//! 5. [`confirm_saved`] drops a trade from the journal once the players' saved files show what it did.
//!
//! What is promised: a stack is in an inventory a restart will find, in the mail or in the journal, never in two
//! of them and never in none. The one thing that can't be recovered is what a kill takes from a stack the players
//! changed after their last save (a count that grew): the file is then taken as far as it matches, and the log says
//! what it could not take.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use mod_api::ItemStack;

use super::{Out, Smp, decode_stack, encode_stack, save, state, swapped, tell};
use crate::host::{Game, Locate};
use crate::{smp_auction, smp_store, smp_trade, swap, txlog};

/// The note on a parcel of a trade that could not be delivered.
const TRADE_MAIL: &str = "a trade";

static NEXT_TX: AtomicU64 = AtomicU64::new(1);

/// A swap across regions in its steps: the trade (a copy, its players' offers as they were confirmed), the id of the
/// player whose click settled it, and its id in the journal.
#[derive(Clone)]
pub(super) struct Swap {
    uuid: u128,
    t: smp_trade::Trade<ItemStack>,
    tx: String,
}

impl Swap {
    fn ids(&self) -> (u128, u128) {
        (self.t.sides[0].uuid, self.t.sides[1].uuid)
    }
    /// The stacks of side `i`'s offer.
    fn stacks(&self, i: usize) -> Vec<ItemStack> {
        self.t.sides[i]
            .offer
            .iter()
            .map(|(_, s)| s.clone())
            .collect()
    }
    fn offers(&self) -> [Vec<ItemStack>; 2] {
        [self.stacks(0), self.stacks(1)]
    }
    /// The id of the parcel of side `i`'s offer.
    fn pid(&self, i: usize) -> String {
        format!("{}.{i}", self.tx)
    }
    /// The swap is over: `Ok` when the trade was made (its stacks are delivered or kept), `Err` when nothing was
    /// paid and both offers are on their way home.
    fn done(self, game: &mut Game<'_>, result: Result<(), String>) {
        swapped(game, self.uuid, self.t, result);
    }
}

/// Writes everything the SMP holds to the disk now: the journal, the money and the mail are one file.
fn persist(smp: &mut Smp) -> Result<(), String> {
    let economy = smp.economy.as_mut().map_err(|e| e.to_string())?;
    if let Some(auction) = smp.auction.as_mut() {
        auction.store(economy)
    }
    economy.set_ext("trades", smp.journal.value());
    economy.commit_trade()?;
    smp.journal.take_dirty();
    Ok(())
}

/// The trade written down as `Planned` (to the disk), before any inventory is touched.
pub(super) fn begin(
    game: &Game<'_>,
    smp: &mut Smp,
    uuid: u128,
    t: &smp_trade::Trade<ItemStack>,
) -> Result<Swap, String> {
    let id = format!("{:x}-{:x}", crate::now_ms(), NEXT_TX.fetch_add(1, Relaxed));
    let [a, b] = &t.sides;
    let parcel = |i: usize,
                  from: &smp_trade::Side<ItemStack>,
                  to: &smp_trade::Side<ItemStack>|
     -> Result<txlog::Parcel, String> {
        let items = from
            .offer
            .iter()
            .map(|(slot, stack)| {
                Ok(txlog::Item {
                    slot: u32::try_from(*slot).ok(),
                    data: encode_stack(game, stack)
                        .ok_or("a stack in the trade can't be written down")?,
                    item: game.item_id(stack),
                    count: stack.count(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(txlog::Parcel {
            id: format!("{id}.{i}"),
            from: Some(txlog::Place::new(from.uuid, "player")),
            to: txlog::Place::new(to.uuid, "player"),
            items,
            done: None,
            retaking: false,
            mailed: false,
            note: String::new(),
        })
    };
    let tx = txlog::Tx {
        id: id.clone(),
        state: txlog::State::Planned,
        parcels: vec![parcel(0, a, b)?, parcel(1, b, a)?],
        at: crate::now_ms(),
    };
    smp.journal.begin(tx)?;
    if let Err(e) = persist(smp) {
        smp.journal.forget(&id);
        return Err(format!("the trade's journal {e}"));
    }
    Ok(Swap {
        uuid,
        t: t.clone(),
        tx: id,
    })
}

/// The first step runs at the next tick and never now: `settle` holds the SMP's state, which a step that ends the
/// swap takes again. Guarded: if the job never runs, nothing was taken yet and the trade is refused.
pub(super) fn start(game: &mut Game<'_>, sw: Swap) {
    let (a, _) = sw.ids();
    let expired = sw.clone();
    game.later_guarded(
        a,
        1,
        move |g| abort(g, expired, [false, false], "the first player left".into()),
        move |ga| take_a(ga, sw),
    );
}

/// Step 1, where A is: A's offer out of A, if it is all still there and B's will fit.
fn take_a(game: &mut Game<'_>, sw: Swap) {
    let (a, _) = sw.ids();
    match game.native_take_offer(a, &sw.t.sides[0].offer, &sw.stacks(1), &sw.pid(0)) {
        Ok(()) => take_b(game, sw),
        Err(e) => {
            let why = format!("{}: {e}", sw.t.sides[0].name);
            abort(game, sw, [false, false], why);
        }
    }
}

/// One player's inventory in the game that holds them, for the steps of `swap.rs`: what it takes is marked
/// `take_id`, what it puts in `put_id`.
struct Here<'a, 'b> {
    game: &'a mut Game<'b>,
    uuid: u128,
    offer: &'a [(usize, ItemStack)],
    take_id: String,
    put_id: String,
}

impl swap::Inventory<ItemStack> for Here<'_, '_> {
    fn take(&mut self, incoming: &[ItemStack]) -> Result<(), String> {
        self.game
            .native_take_offer(self.uuid, self.offer, incoming, &self.take_id)
    }
    fn put(&mut self, stacks: &[ItemStack]) -> Result<(), String> {
        self.game
            .native_put_stacks(self.uuid, stacks, &self.put_id, None)
    }
}

/// Step 2, where B is: B's offer out of B, if it is all still there and A's will fit; then the money, now that both
/// offers are out; then A's stacks into B. Guarded: A's offer is already out of A, so if the job never runs (B
/// left) it goes back to A and the trade is refused.
fn take_b(game: &mut Game<'_>, sw: Swap) {
    let (_, b) = sw.ids();
    let expired = sw.clone();
    game.at_guarded(
        b,
        move |g| abort(g, expired, [true, false], "the other player left".into()),
        move |gb| {
            let offers = sw.offers();
            let dir = gb.native_world_dir();
            let taken = swap::take_b(
                &mut Here {
                    game: &mut *gb,
                    uuid: b,
                    offer: &sw.t.sides[1].offer,
                    take_id: sw.pid(1),
                    put_id: sw.pid(0),
                },
                &offers,
                || pay_trade(dir, &sw),
            );
            match taken {
                swap::Taken::Refused { refusal } => {
                    let why = match refusal.side {
                        Some(i) => format!("{}: {}", sw.t.sides[i].name, refusal.why),
                        None => refusal.why,
                    };
                    // B's offer is out only when it was the payment that failed.
                    let b_out = refusal.side.is_none();
                    abort(gb, sw, [true, b_out], why);
                }
                swap::Taken::Paid => {
                    // A's offer is in B already, or `settle_parcel` puts it there again and, failing that, mails it.
                    settle_parcel(gb, &sw.tx, &sw.pid(0), true);
                    give_a(gb, sw);
                }
            }
        },
    );
}

/// The money of a trade, moved once, in step 2 when both offers are out of their inventories (a payer who spent it
/// since the click refuses the trade there, with nothing paid). The journal says `Paid` in the same write, and
/// this returns only when that write is on the disk: a stack is delivered after it, never before. A write that
/// fails undoes the payment.
fn pay_trade(dir: Option<PathBuf>, sw: &Swap) -> Result<(), String> {
    let dir = dir.ok_or("the world is closing")?;
    let mut guard = state(dir.join(smp_store::DIR));
    let smp = guard.as_mut().expect("opened");
    let [a, b] = &sw.t.sides;
    let net = a.money - b.money;
    let transfer = |economy: &mut crate::smp_economy::Economy, kind: &str, back: bool| match net
        .signum()
        .saturating_mul(if back { -1 } else { 1 })
    {
        1 => economy.transfer(kind, a.uuid, b.uuid, net.abs()),
        -1 => economy.transfer(kind, b.uuid, a.uuid, net.abs()),
        _ => Ok(()),
    };
    {
        let Smp {
            economy, journal, ..
        } = &mut *smp;
        let Ok(economy) = economy else {
            return Err("the economy is off".into());
        };
        if economy.balance(a.uuid) < a.money || economy.balance(b.uuid) < b.money {
            return Err("one of you no longer has the money offered".into());
        }
        if let Err(e) = transfer(economy, "trade_money", false) {
            let _ = economy.record(serde_json::json!({ "kind": "trade_failed", "why": &e }));
            return Err(e);
        }
        if !journal.decide(&sw.tx, txlog::State::Paid) {
            let _ = transfer(economy, "trade_money_refund", true);
            return Err("the trade was already decided".into());
        }
    }
    if let Err(e) = persist(smp) {
        let Smp {
            economy, journal, ..
        } = &mut *smp;
        journal.undecide(&sw.tx);
        if let Ok(economy) = economy {
            let _ = transfer(economy, "trade_money_refund", true);
        }
        let _ = persist(smp);
        return Err(format!("the payment {e}"));
    }
    Ok(())
}

/// Step 3, where A is: B's stacks into A (the trade is made and paid): into A's inventory where A is, else, when
/// they have no room or have left, into A's mail. Guarded: a job that never runs mails them.
fn give_a(game: &mut Game<'_>, sw: Swap) {
    let (a, _) = sw.ids();
    let (tx, parcel) = (sw.tx.clone(), sw.pid(1));
    let (tx_there, parcel_there) = (tx.clone(), parcel.clone());
    let expired = sw.clone();
    game.at_guarded(
        a,
        move |g| {
            settle_parcel(g, &tx, &parcel, false);
            expired.done(g, Ok(()));
        },
        move |ga| {
            settle_parcel(ga, &tx_there, &parcel_there, false);
            sw.done(ga, Ok(()));
        },
    );
}

/// The swap is over before the payment: the decision is `Aborted`, and each parcel that left its player goes back
/// to them (`out[i]`: whether side `i`'s offer came out). A parcel that never left is ended at once. A move that
/// was paid meanwhile stays paid: its parcels are delivered and the trade is told as made.
fn abort(game: &mut Game<'_>, sw: Swap, out: [bool; 2], why: String) {
    let Some(dir) = game.native_world_dir() else {
        return sw.done(game, Err(why));
    };
    let paid = {
        let mut guard = state(dir.join(smp_store::DIR));
        let smp = guard.as_mut().expect("opened");
        if smp.journal.decide(&sw.tx, txlog::State::Aborted) {
            for (i, out) in out.iter().enumerate() {
                if !out {
                    smp.journal.done(&sw.tx, &sw.pid(i), "never-out");
                }
            }
            if let Err(e) = persist(smp) {
                log::error!("[smp] the abort of trade {} {e}", sw.tx);
            }
            false
        } else {
            smp.journal
                .tx(&sw.tx)
                .is_some_and(|t| t.state == txlog::State::Paid)
        }
    };
    if paid {
        for i in 0..2 {
            settle_parcel(game, &sw.tx, &sw.pid(i), true);
        }
        return sw.done(game, Ok(()));
    }
    // B is still local if we took B's offer. Keep both menus locked until A's
    // region has also returned its offer. Otherwise refresh removes the temporarily
    // empty slot and the next confirmation silently trades a different offer.
    if out[1] {
        settle_parcel(game, &sw.tx, &sw.pid(1), true);
    }
    if !out[0] {
        return sw.done(game, Err(why));
    }
    let expired = sw.clone();
    let on_expiry = why.clone();
    game.at_guarded(
        sw.ids().0,
        move |g| {
            settle_parcel(g, &expired.tx, &expired.pid(0), false);
            expired.done(g, Err(on_expiry));
        },
        move |g| {
            settle_parcel(g, &sw.tx, &sw.pid(0), false);
            sw.done(g, Err(why));
        },
    );
}

fn decode_all(game: &Game<'_>, p: &txlog::Parcel) -> Option<Vec<ItemStack>> {
    p.items
        .iter()
        .map(|item| decode_stack(game, &item.data))
        .collect()
}

/// Delivers one parcel to the player the decision sends it to: into their inventory when they are where this game
/// is (`hop`: or at the next tick of the region that holds them), else into their mail. Doing it twice does it
/// once: the player's own marks say whether it is in their inventory, the journal whether it is in their mail.
pub(super) fn settle_parcel(game: &mut Game<'_>, tx: &str, parcel: &str, hop: bool) {
    let Some(dir) = game.native_world_dir() else {
        return;
    };
    let found = {
        let mut guard = state(dir.join(smp_store::DIR));
        guard
            .as_mut()
            .expect("opened")
            .journal
            .parcel(tx, parcel)
            .map(|(t, p)| (t.state, p.clone()))
    };
    let Some((decided, p)) = found else {
        return;
    };
    if p.done.is_some() || p.mailed {
        return;
    }
    let dest = match decided {
        txlog::State::Paid => Some(p.to.clone()),
        txlog::State::Aborted => p.from.clone(),
        txlog::State::Planned => None,
    };
    let Some(owner) = dest.as_ref().and_then(txlog::Place::id) else {
        return;
    };
    let (tx, parcel) = (tx.to_owned(), parcel.to_owned());
    match game.locate(owner) {
        Locate::Here => settle_here(game, &tx, &p, decided, owner),
        Locate::Elsewhere if hop => {
            let (tx_late, parcel_late) = (tx.clone(), parcel.clone());
            // Their region does it at its next tick; a job that never runs is settled where it can be (the mail).
            game.at_guarded(
                owner,
                move |g| settle_parcel(g, &tx_late, &parcel_late, false),
                move |g| settle_parcel(g, &tx, &parcel, false),
            );
        }
        Locate::Elsewhere | Locate::Offline => settle_away(game, &tx, &p, decided, owner),
    }
}

/// The parcel's owner is in this game: their marks say what their inventory holds now.
fn settle_here(
    game: &mut Game<'_>,
    tx: &str,
    p: &txlog::Parcel,
    decided: txlog::State,
    owner: u128,
) {
    let flags = game.native_marks(owner, &p.id).unwrap_or(0);
    if flags & txlog::IN != 0 {
        // Already in this inventory: the saved file confirms it (`confirm_saved`).
        return;
    }
    if decided == txlog::State::Aborted && flags & txlog::OUT == 0 {
        // It never left this inventory as it is now (a region the watchdog let go lost the take, and the player's
        // file still holds the stacks).
        end(game, tx, &p.id, "never-out");
        return;
    }
    let Some(stacks) = decode_all(game, p) else {
        keep(game, tx, &p.id, "a stack can't be read back");
        return;
    };
    let original = (decided == txlog::State::Aborted).then_some(p.items.as_slice());
    if let Err(e) = game.native_put_stacks(owner, &stacks, &p.id, original) {
        mail(game, tx, p, owner, &e);
    }
}

/// The parcel's owner is not in this game and can't be reached from here: their mail takes what is owed to them.
/// What goes back to the player it came from waits unless their saved file shows the stacks are out of it (an
/// offline player's file as far as the game saved it: absence says nothing, because the save may be pending).
fn settle_away(
    game: &mut Game<'_>,
    tx: &str,
    p: &txlog::Parcel,
    decided: txlog::State,
    owner: u128,
) {
    match decided {
        txlog::State::Paid => mail(game, tx, p, owner, "they are not on"),
        txlog::State::Aborted => match game.native_saved_marks(owner, &p.id) {
            Some(f) if f & txlog::IN != 0 => end(game, tx, &p.id, "confirmed"),
            Some(f) if f & txlog::OUT != 0 => mail(game, tx, p, owner, "they are not on"),
            _ => keep(game, tx, &p.id, "waits for its owner to be on"),
        },
        txlog::State::Planned => {}
    }
}

/// A parcel ended without a file the mod keeps: `how`.
fn end(game: &mut Game<'_>, tx: &str, parcel: &str, how: &str) {
    let Some(dir) = game.native_world_dir() else {
        return;
    };
    let mut guard = state(dir.join(smp_store::DIR));
    let smp = guard.as_mut().expect("opened");
    if smp.journal.done(tx, parcel, how) {
        save(smp);
    }
}

/// A parcel is held back, and the journal says why.
fn keep(game: &mut Game<'_>, tx: &str, parcel: &str, why: &str) {
    log::warn!("[smp] trade {tx}: parcel {parcel} is kept in the journal: {why}");
    let Some(dir) = game.native_world_dir() else {
        return;
    };
    let mut guard = state(dir.join(smp_store::DIR));
    let smp = guard.as_mut().expect("opened");
    smp.journal.note(tx, parcel, why);
    save(smp);
}

/// A parcel into its owner's auction-house mail (`/ah claim`), written to the disk with the journal's note that it
/// ended: one write, so that a kill leaves it in the mail or in the journal and not in both. A world with no
/// auction house keeps it in the journal.
fn mail(game: &mut Game<'_>, tx: &str, p: &txlog::Parcel, owner: u128, why: &str) {
    let Some(dir) = game.native_world_dir() else {
        return;
    };
    let count: u32 = p.items.iter().map(|i| i.count).sum();
    {
        let mut guard = state(dir.join(smp_store::DIR));
        let smp = guard.as_mut().expect("opened");
        if smp
            .journal
            .parcel(tx, &p.id)
            .is_none_or(|(_, q)| q.done.is_some() || q.mailed)
        {
            return;
        }
        let Some(auction) = smp.auction.as_mut() else {
            smp.journal
                .note(tx, &p.id, "the auction house is off: kept in the journal");
            log::error!(
                "[smp] trade {tx}: parcel {} can't be mailed, the auction house is off",
                p.id
            );
            return;
        };
        for item in &p.items {
            auction.mail_whole(
                owner,
                smp_auction::Whole {
                    item: item.item.clone(),
                    count: item.count,
                    data: item.data.clone(),
                },
                TRADE_MAIL,
            );
        }
        if smp
            .journal
            .parcel(tx, &p.id)
            .is_some_and(|(t, _)| t.state == txlog::State::Paid)
        {
            smp.journal.mark_mailed(tx, &p.id);
        } else {
            smp.journal.done(tx, &p.id, "mailed");
        }
        if let Err(e) = persist(smp) {
            log::error!("[smp] trade {tx}: the mail of parcel {} {e}", p.id);
        }
    }
    log::info!(
        "[smp] trade {tx}: {count} items mailed to {}: {why}",
        smp_store::uuid_string(owner)
    );
    tell(
        game,
        owner,
        vec![Out::Error(format!(
            "{count} items from your trade couldn't go into your inventory: they wait in your mail (/ah claim)."
        ))],
    );
}

/// A player joined (in their region, a tick later): the marks of moves that are over are taken off them, and what
/// the journal still has for them is put right from what their inventory holds now. A region the watchdog let go
/// lost its players' last unsaved changes, so a trade that was paid may find their offer back in the inventory
/// the file holds: it is taken again before they can use it.
pub(super) fn joined(game: &mut Game<'_>, uuid: u128) {
    game.later(uuid, 1, move |g| reconcile(g, uuid));
}

fn reconcile(game: &mut Game<'_>, uuid: u128) {
    let Some(dir) = game.native_world_dir() else {
        return;
    };
    let (listed, open): (HashSet<String>, Vec<(String, txlog::State, txlog::Parcel)>) = {
        let mut guard = state(dir.join(smp_store::DIR));
        let journal = &guard.as_mut().expect("opened").journal;
        (
            journal
                .txs
                .iter()
                .flat_map(|t| t.parcels.iter().map(|p| p.id.clone()))
                .collect(),
            journal
                .open_for(uuid)
                .into_iter()
                .map(|(t, p)| (t.id.clone(), t.state, p.clone()))
                .collect(),
        )
    };
    game.native_clean_marks(uuid, |id| listed.contains(id));
    let me = txlog::uuid_hex(uuid);
    let is_from = |p: &txlog::Parcel| p.from.as_ref().is_some_and(|f| f.uuid == me);
    for (tx, decided, p) in open {
        match decided {
            txlog::State::Planned => {}
            txlog::State::Paid => {
                if is_from(&p)
                    && game
                        .native_marks(uuid, &p.id)
                        .is_some_and(|f| f & txlog::OUT == 0)
                {
                    retake(game, uuid, &tx, &p);
                }
                if p.to.uuid == me {
                    settle_parcel(game, &tx, &p.id, true);
                }
            }
            txlog::State::Aborted => {
                if is_from(&p) {
                    settle_parcel(game, &tx, &p.id, true);
                }
            }
        }
    }
}

/// A paid trade's offer that is back in its owner's inventory (the take was lost with an unsaved region): taken
/// out again, from the slots that hold exactly those stacks.
fn retake(game: &mut Game<'_>, uuid: u128, tx: &str, p: &txlog::Parcel) {
    let Some(stacks) = decode_all(game, p) else {
        return keep(game, tx, &p.id, "a stack can't be read back");
    };
    let held = game.native_player_stacks(uuid).unwrap_or_default();
    let mut used = vec![false; held.len()];
    let (mut offer, mut missing) = (Vec::new(), 0);
    for stack in &stacks {
        match (0..held.len()).find(|&i| !used[i] && held[i].as_ref() == Some(stack)) {
            Some(i) => {
                used[i] = true;
                offer.push((i, stack.clone()));
            }
            None => missing += 1,
        }
    }
    if let Err(e) = game.native_take_offer(uuid, &offer, &[], &p.id) {
        return keep(
            game,
            tx,
            &p.id,
            &format!("their offer couldn't be taken again: {e}"),
        );
    }
    if missing > 0 {
        log::error!(
            "[smp] trade {tx}: {missing} stack(s) of {}'s offer were not in their inventory when it was taken again",
            smp_store::uuid_string(uuid)
        );
        keep(
            game,
            tx,
            &p.id,
            "part of their offer was not in their inventory when it was taken again",
        );
    }
}

/// Once in a while, in the global tick (it reads files and no inventory): the moves whose parcels the players'
/// saved files now show are dropped from the journal.
pub(super) fn confirm_saved(game: &Game<'_>, smp: &mut Smp) {
    if smp.journal.txs.is_empty() {
        return;
    }
    let mut confirmed = Vec::new();
    for tx in &smp.journal.txs {
        for p in tx.parcels.iter().filter(|p| p.done.is_none()) {
            let saved = |place: &txlog::Place, flag: u8| {
                place
                    .id()
                    .and_then(|u| game.native_saved_marks(u, &p.id))
                    .is_some_and(|f| f & flag == flag)
            };
            let ok = match tx.state {
                txlog::State::Paid => {
                    (p.mailed || saved(&p.to, txlog::IN))
                        && p.from.as_ref().is_none_or(|f| saved(f, txlog::OUT))
                }
                txlog::State::Aborted => p.from.as_ref().is_some_and(|f| saved(f, txlog::IN)),
                txlog::State::Planned => false,
            };
            if ok {
                confirmed.push((tx.id.clone(), p.id.clone()));
            }
        }
    }
    for (tx, parcel) in confirmed {
        smp.journal.done(&tx, &parcel, "confirmed");
    }
    smp.journal.sweep();
}

/// The world has opened and nobody is on: whatever a kill left in the journal is settled from the players' saved
/// files, which are all there is. A trade that was only planned is voided; one that was paid is finished:
/// a parcel the source's file still holds is taken out of it, and one the destination's file lacks goes to their
/// mail. Everything is decided by the marks in the files and written to the disk before this returns.
pub(super) fn recover(game: &mut Game<'_>) {
    let Some(dir) = game.native_world_dir() else {
        return;
    };
    let txs: Vec<txlog::Tx> = {
        let mut guard = state(dir.join(smp_store::DIR));
        guard.as_mut().expect("opened").journal.txs.clone()
    };
    if txs.is_empty() {
        return;
    }
    log::warn!(
        "[smp] {} trade(s) were in flight when the server stopped: settling them from the saved files",
        txs.len()
    );
    for tx in txs {
        let decided = match tx.state {
            txlog::State::Planned => {
                let mut guard = state(dir.join(smp_store::DIR));
                guard
                    .as_mut()
                    .expect("opened")
                    .journal
                    .decide(&tx.id, txlog::State::Aborted);
                txlog::State::Aborted
            }
            other => other,
        };
        for p in tx.parcels.iter().filter(|p| p.done.is_none()) {
            // A player with no file has nothing in it: what left them is in no file.
            let marks = |place: &txlog::Place, none: u8| {
                place
                    .id()
                    .and_then(|u| game.native_saved_marks(u, &p.id))
                    .unwrap_or(none)
            };
            let from = p.from.as_ref().map_or(0, |f| marks(f, txlog::OUT));
            let to = if p.mailed { txlog::IN } else { marks(&p.to, 0) };
            let plan = txlog::plan_startup(decided, p, from, to);
            if plan.take
                && let Err(e) = take_from_file(game, &tx.id, p)
            {
                keep(game, &tx.id, &p.id, &e);
                continue;
            }
            match (plan.keep_for, plan.done) {
                (Some(place), _) => {
                    if let Some(owner) = place.id() {
                        mail(
                            game,
                            &tx.id,
                            p,
                            owner,
                            "the server stopped during the trade",
                        );
                        if decided == txlog::State::Paid {
                            let mut guard = state(dir.join(smp_store::DIR));
                            let j = &mut guard.as_mut().expect("opened").journal;
                            if j.parcel(&tx.id, &p.id).is_some_and(|(_, q)| q.mailed) {
                                j.done(&tx.id, &p.id, "mailed");
                            }
                        }
                    }
                }
                (None, Some(how)) => end(game, &tx.id, &p.id, how),
                (None, None) => {}
            }
        }
    }
    let mut guard = state(dir.join(smp_store::DIR));
    let smp = guard.as_mut().expect("opened");
    smp.journal.sweep();
    if let Err(e) = persist(smp) {
        log::error!("[smp] the journal of trades {e}");
    }
}

/// A paid parcel the source's saved file still holds (its take was never saved): taken out of the file, each stack
/// from the slot that holds exactly it. It is written down first that this began, so that a kill during it, which
/// leaves some stacks taken, is finished by the next start without taking anything else.
fn take_from_file(game: &mut Game<'_>, tx: &str, p: &txlog::Parcel) -> Result<(), String> {
    let from = p
        .from
        .as_ref()
        .and_then(txlog::Place::id)
        .ok_or("no source")?;
    let dir = game.native_world_dir().ok_or("no world")?;
    let stacks = decode_all(game, p).ok_or("a stack can't be read back")?;
    {
        let mut guard = state(dir.join(smp_store::DIR));
        let smp = guard.as_mut().expect("opened");
        smp.journal.retaking(tx, &p.id);
        persist(smp)?;
    }
    game.native_file_take(from, &p.items, &stacks, p.retaking)
}
