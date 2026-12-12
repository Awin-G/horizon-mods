//! `/invsee` and `/endersee` in the game: the menus, their clicks, the inventories through the
//! mod API. Each move is in `staff.log` before it is made, and closing the menu tells the staff
//! what moved. Ported from the SMP.
//!
//! With regions on, the operator's menu is in the operator's region and the target's inventory in
//! the target's: a read of it runs there (`far::at`), and the result comes back to the operator's
//! menu. A move between two regions is a take in one and a give in the other; the stack is in
//! neither inventory in between, so a refusal in the second puts it back, never a copy. A step
//! that never runs (its player left and the engine pruned it) is guarded (`far.rs`): the stack
//! goes back where it can; where nothing took it, it is written to `owed.json` (`invsee-owed` in `staff.log`)
//! and handed back to its owner the next time they are on with room.
//! While a menu is open its refresh is a chain of tasks in the operator's region, re-armed
//! whether or not a read lands, so a target logging out cannot freeze the menu.

use std::sync::{Arc, Mutex};

use mod_api::{ItemStack, PlayerInventoryKind, PlayerInventoryMove, ServerHost};

use crate::far;
use crate::invsee::{self, Cell, Click, Kind, Move, MovePlan, Stack, Summary, World};
use crate::staffmode::MARK;
use crate::state::{self, Actor};
use crate::txlog::{self, IN, Item, OUT, Parcel, Place, State, Tx};
use crate::{menu, modes, perm, store};

/// A stack with its item id, which the stack alone can't give without the game.
#[derive(Clone, Debug, PartialEq)]
pub struct Held {
    id: String,
    stack: ItemStack,
}

impl Stack for Held {
    fn id(&self) -> String {
        self.id.clone()
    }
    fn count(&self) -> u32 {
        self.stack.count()
    }
}

fn held(host: &dyn ServerHost, stack: ItemStack) -> Held {
    Held {
        id: stack.item().id(host),
        stack,
    }
}

fn game_kind(kind: Kind) -> PlayerInventoryKind {
    match kind {
        Kind::Player => PlayerInventoryKind::Player,
        Kind::Ender => PlayerInventoryKind::Ender,
    }
}

/// Whether the stack is a staff kit item, which never leaves its holder.
pub fn is_kit(stack: &ItemStack) -> bool {
    stack.components().is_some_and(|c| {
        matches!(
            c.as_nbt().get(&"minecraft:custom_data".into()),
            Some(mod_api::Tag::Compound(data)) if data.contains_key(&MARK.into())
        )
    })
}

/// What a read of a player's inventory gave: the slots and whether they are live, or why not.
type Read = Result<(Vec<Option<Held>>, bool), String>;

/// A read made already, where the player is, for the rules to take as theirs: `with_view` lends
/// it as the world, and the closures that use it build their own `Preloaded(Some(read))`.
struct Preloaded(Option<Read>);

impl World<Held> for Preloaded {
    fn read(&mut self, _: u128, _: Kind) -> Read {
        self.0
            .take()
            .unwrap_or_else(|| Err("nothing was read".into()))
    }
}

/// A player's inventory, from the game that holds them or their file.
fn read_here(host: &mut dyn ServerHost, uuid: u128, kind: Kind) -> Read {
    let snapshot = host
        .server_player_inventory(uuid, game_kind(kind))
        .map_err(|e| e.to_string())?;
    Ok((
        snapshot
            .slots
            .into_iter()
            .map(|s| s.map(|s| held(host, s)))
            .collect(),
        snapshot.online,
    ))
}

/// Reads `target`'s inventory where they are, then runs `then` in `op`'s game with what was read: at once when
/// this game holds them or they are not on (their file), else in the region that holds them, and back. The
/// target leaving in between reads their file here instead, so `then` always runs (unless the operator themself
/// left before the read came back, which the caller's next refresh or close picks up).
fn read_at(
    host: &mut dyn ServerHost,
    op: u128,
    target: u128,
    kind: Kind,
    then: impl FnOnce(&mut dyn ServerHost, Read) + Send + 'static,
) {
    if far::holds(host, target) || !far::is_online(host, target) {
        let read = read_here(host, target, kind);
        return then(host, read);
    }
    // Shared so the fallback below can still run `then` when the asked-for task was dropped unrun.
    let then = Arc::new(Mutex::new(Some(then)));
    let back = then.clone();
    let asked = far::at(host, target, move |there| {
        let read = read_here(there, target, kind);
        let back = back.clone();
        let _ = far::at(there, op, move |here| {
            if let Some(run) = back.lock().unwrap_or_else(|e| e.into_inner()).take() {
                run(here, read);
            }
        });
    });
    if !asked && let Some(run) = then.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let read = read_here(host, target, kind);
        run(host, read);
    }
}

/// `/invsee` and `/endersee`, and the kit's inventory book: queued to open at the next tick,
/// since inventories can't be reached while the asking player is the one acting.
pub fn ask(host: &mut dyn ServerHost, actor: &Actor, target: u128, name: &str, kind: Kind) {
    let Some(viewer) = actor.uuid else {
        return actor.answer(host, "needs-player", &[]);
    };
    // Your own inventory would move stacks into itself; your own ender chest is a second
    // container, so you may open it.
    if viewer == target && kind == Kind::Player {
        return actor.answer(host, "invsee-own", &[]);
    }
    if viewer != target && !actor.may_act_on(host, target) {
        return actor.answer(host, "rank", &[("player", name)]);
    }
    if kind == Kind::Player && state::with(|s| s.modes.holds(target)) == Some(true) {
        return actor.answer(host, "invsee-staff-mode", &[("player", name)]);
    }
    state::with(|s| {
        s.invsee_pending.retain(|p| p.0 != viewer);
        s.invsee_pending
            .push((viewer, target, name.to_owned(), kind));
    });
}

fn cells(host: &dyn ServerHost, viewer: u128) -> Vec<Option<ItemStack>> {
    let layout = state::with(|s| s.invsee.layout(viewer)).unwrap_or_default();
    layout
        .into_iter()
        .map(|cell| match cell {
            Cell::Empty => None,
            Cell::Stack(held) => Some(held.stack),
            Cell::Filler => menu::item(host, "minecraft:gray_stained_glass_pane", " "),
            Cell::OffHandLabel => menu::keyed(
                host,
                "minecraft:light_gray_stained_glass_pane",
                "invsee-offhand",
                &[],
            ),
            Cell::Close => menu::keyed(host, "minecraft:barrier", "invsee-close", &[]),
            Cell::Info { name, online, busy } => {
                let (key, error) = match &busy {
                    Some(error) => ("invsee-info-busy", error.as_str()),
                    None if online => ("invsee-info-online", ""),
                    None => ("invsee-info-offline", ""),
                };
                menu::keyed(
                    host,
                    "minecraft:player_head",
                    key,
                    &[("player", &name), ("error", error)],
                )
            }
        })
        .collect()
}

/// The ticks between a menu's refreshes: one second.
const REFRESH: u32 = 20;

/// Opens the menus asked for. Open menus refresh themselves (see [`refresh`]), each in its
/// operator's region; this tick only flushes jobs whose player left before they ran.
pub fn tick(host: &mut dyn ServerHost, second: bool) {
    far::sweep_expired(host);
    if second {
        deliver_owed(host);
    }
    let pending = state::with(|s| std::mem::take(&mut s.invsee_pending)).unwrap_or_default();
    for (viewer, target, name, kind) in pending {
        // In the operator's game, a tick after the ask: menus are theirs to open and own.
        far::later(host, viewer, 1, move |h| {
            open(h, viewer, target, name, kind)
        });
    }
}

/// Once a second while the operator's menu is open (in the operator's game, wherever they walk): the menu read
/// again. The next refresh is armed before the read is asked for, so a read that never lands (the target left
/// mid-read, the return task dropped) cannot freeze the menu: the refresh after this one asks again. An
/// operator gone has the menu closed and summed up here too, not only in `left`.
fn refresh(host: &mut dyn ServerHost, op: u128, chain: u64) {
    if state::with(|s| s.invsee_chain.get(&op) == Some(&chain)) != Some(true) {
        return;
    }
    if host.player(op).is_none() || !still_allowed(host, op) {
        state::with(|s| {
            s.invsee_chain.remove(&op);
            s.invsee_busy.remove(&op);
        });
        close(host, op);
        return;
    }
    far::later(host, op, REFRESH, move |h| refresh(h, op, chain));
    let view = state::with(|s| s.invsee.views.get(&op).map(|v| (v.target, v.kind))).flatten();
    let Some((target, kind)) = view else {
        state::with(|s| s.invsee_chain.remove(&op));
        return;
    };
    read_at(host, op, target, kind, move |h, read| {
        if state::with(|s| s.invsee_chain.get(&op) == Some(&chain)) != Some(true) {
            return;
        }
        let changed = with_view(h, |invsee, _| {
            invsee.refresh(op, &mut Preloaded(Some(read)))
        });
        if changed == Some(true) {
            let items = cells(h, op);
            menu::set_items(h, op, items);
        }
    });
}

/// Whether `viewer` may still see the inventory their menu shows: the kind's node, and a rank
/// above the target's.
fn still_allowed(host: &mut dyn ServerHost, viewer: u128) -> bool {
    let view = state::with(|s| s.invsee.views.get(&viewer).map(|v| (v.kind, v.target))).flatten();
    let Some((kind, target)) = view else {
        return false;
    };
    let node = match kind {
        Kind::Ender => perm::ENDERSEE,
        Kind::Player => perm::INVSEE,
    };
    perm::has(host, viewer, node)
        && (viewer == target || Actor::player(host, viewer).may_act_on(host, target))
}

/// Lends the views together with a world, the state taken out so a host call can't meet it held. The closures
/// here read through their own `Preloaded`, the world lent is a placeholder that refuses.
fn with_view<R>(
    _host: &mut dyn ServerHost,
    f: impl FnOnce(&mut invsee::Invsee<Held>, &mut dyn World<Held>) -> R,
) -> Option<R> {
    let mut views = state::with(|s| std::mem::take(&mut s.invsee))?;
    let result = f(&mut views, &mut Preloaded(None));
    state::with(|s| s.invsee = views);
    Some(result)
}

/// The operator's game, a tick after the ask: reads the target, opens the menu on it.
fn open(host: &mut dyn ServerHost, viewer: u128, target: u128, name: String, kind: Kind) {
    read_at(host, viewer, target, kind, move |host, read| {
        let opened = with_view(host, |invsee, _| {
            invsee.open(viewer, target, &name, kind, &mut Preloaded(Some(read)))
        });
        match opened {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                let line = state::message("invsee-failed", &[("player", &name), ("error", &error)]);
                return state::tell(host, viewer, line);
            }
            None => return,
        }
        let title = match kind {
            Kind::Player => "invsee-title",
            Kind::Ender => "endersee-title",
        };
        let title = state::message(title, &[("player", &name)]);
        let items = cells(host, viewer);
        // The view gets its window after the open, so the menu this replaces doesn't close it.
        let view = state::with(|s| s.invsee.views.remove(&viewer)).flatten();
        let window = menu::open(host, viewer, invsee::ROWS, title, items);
        if let (Some(window), Some(mut view)) = (window, view) {
            view.window = Some(window);
            let chain = state::with(|s| {
                s.invsee_next += 1;
                let chain = s.invsee_next;
                s.invsee_chain.insert(viewer, chain);
                s.invsee.views.insert(viewer, view);
                chain
            });
            let actor = Actor::player(host, viewer);
            let action = match kind {
                Kind::Player => "invsee",
                Kind::Ender => "endersee",
            };
            let _ = state::record(&actor, action, Some((target, &name)), "opened");
            if let Some(chain) = chain {
                far::later(host, viewer, REFRESH, move |h| refresh(h, viewer, chain));
            }
        } else {
            state::with(|s| {
                s.invsee.views.remove(&viewer);
                s.invsee_chain.remove(&viewer);
            });
        }
    });
}

fn close(host: &mut dyn ServerHost, viewer: u128) {
    let Some(Some(moved)) = state::with(|s| {
        s.invsee_chain.remove(&viewer);
        s.invsee.close(viewer)
    }) else {
        return;
    };
    let actor = Actor::player(host, viewer);
    let Summary {
        target,
        name,
        kind,
        took,
        put,
    } = moved;
    let what = match kind {
        Kind::Player => "inventory",
        Kind::Ender => "ender chest",
    };
    let mut changes = Vec::new();
    if !took.is_empty() {
        changes.push(format!("took {took}"));
    }
    if !put.is_empty() {
        changes.push(format!("put {put}"));
    }
    let line = format!(
        "{} edited {name}'s {what}: {}",
        actor.name,
        changes.join("; ")
    );
    let _ = state::record(
        &actor,
        "invsee-summary",
        Some((target, &name)),
        &changes.join("; "),
    );
    state::notify(
        host,
        perm::INVSEE,
        Some(viewer),
        "invsee-summary",
        &[("line", &line)],
    );
}

fn window_of(viewer: u128) -> Option<i32> {
    state::with(|s| s.invsee.views.get(&viewer).and_then(|v| v.window)).flatten()
}

/// What a move needs to be finished: what the log was told, and the target's name for the summary.
#[derive(Clone)]
struct Ctx {
    m: Move,
    target_name: String,
}

/// Where a player's inventory is, for a move.
#[derive(Clone, Copy)]
enum Where {
    /// This game holds them, or they are not on and their file is moved.
    Here,
    /// Another region holds them.
    Far,
}

fn where_is(host: &dyn ServerHost, uuid: u128) -> Where {
    if far::holds(host, uuid) || !far::is_online(host, uuid) {
        Where::Here
    } else {
        Where::Far
    }
}

/// One stack from `from`'s slot, still exactly `expected`, into `to`'s inventory where it fits whole, or
/// nothing moves: the atomic move, in the game that holds both ends (or either file).
fn move_stack_here(
    host: &mut dyn ServerHost,
    from: (u128, Kind, usize),
    expected: &Held,
    to: (u128, Kind),
) -> Result<(), String> {
    // A menu opened before its player entered staff mode shows their kit.
    if is_kit(&expected.stack) {
        return Err("that is a staff kit item".into());
    }
    let slot = u32::try_from(from.2).map_err(|_| "that stack changed")?;
    let request = PlayerInventoryMove::new(
        (from.0, game_kind(from.1), slot),
        expected.stack.clone(),
        (to.0, game_kind(to.1)),
    );
    host.server_move_inventory_stack(&request)
        .map_err(|e| e.to_string())
}

/// Takes `expected` out of one slot of one player's inventory and puts it nowhere: the caller holds the stack
/// and gives it on with [`give_whole_here`], here or in another region's game (`far::at`).
fn take_stack_here(
    host: &mut dyn ServerHost,
    uuid: u128,
    kind: Kind,
    slot: usize,
    expected: &ItemStack,
) -> Result<(), String> {
    if is_kit(expected) {
        return Err("that is a staff kit item".into());
    }
    let slot = u32::try_from(slot).map_err(|_| "that stack changed")?;
    host.server_take_inventory_stack(uuid, game_kind(kind), slot, expected)
        .map_err(|e| e.to_string())
}

/// Puts `stack` whole into one player's inventory, where it fits, or changes nothing.
fn give_whole_here(
    host: &mut dyn ServerHost,
    uuid: u128,
    kind: Kind,
    stack: &ItemStack,
) -> Result<(), String> {
    host.server_give_inventory_stack(uuid, game_kind(kind), stack)
        .map_err(|e| e.to_string())
}

/// Makes the move `plan` asks for, from the operator's game, and finishes it in the operator's game. Both
/// inventories here: one atomic move. One in another region: a take where the stack is, a give where it goes, and
/// a give back when the second is refused: the stack is in no inventory in between, so never in two. Every far
/// step is guarded: a step that never runs gives the stack back or writes it lost, and clears the busy flag.
fn execute(host: &mut dyn ServerHost, op: u128, plan: MovePlan<Held>, ctx: Ctx) {
    let MovePlan {
        from, to, expected, ..
    } = plan;
    let stack = expected.stack.clone();
    match (where_is(host, from.0), where_is(host, to.0)) {
        (Where::Here, Where::Here) => {
            let r = move_stack_here(host, from, &expected, to);
            finish(host, op, &ctx, r);
        }
        _ => start_move(host, op, from, to, stack, ctx),
    }
}

/// Hands the result of a half of a move that ran elsewhere to the operator's game, where it is finished.
/// Guarded: if that game never runs it (the operator left), nothing is in flight any more, so the expiry only
/// clears the busy flag; the move itself is already in `staff.log` from the click.
fn reply(there: &mut dyn ServerHost, op: u128, ctx: Ctx, result: Result<(), String>) {
    far::at_guarded(
        there,
        op,
        move |_| clear_busy(op),
        move |here| finish(here, op, &ctx, result),
    );
}

fn clear_busy(op: u128) {
    state::with(|s| {
        s.invsee_busy.remove(&op);
    });
}

#[path = "moves.rs"]
mod moves;
pub use moves::recover;
use moves::{deliver_owed, start_move};

/// A move is over, in the operator's game: it is recorded for the summary, the menu shows what both inventories
/// hold now, and the operator is told why nothing moved.
fn finish(host: &mut dyn ServerHost, op: u128, ctx: &Ctx, result: Result<(), String>) {
    let (open, chain) = state::with(|s| {
        s.invsee_busy.remove(&op);
        let open = s.invsee.views.contains_key(&op);
        if result.is_ok() {
            s.invsee.moved(op, &ctx.m);
        }
        (open, s.invsee_chain.get(&op).copied())
    })
    .unwrap_or((false, None));
    if let Err(e) = &result {
        let line = state::message("invsee-nothing-moved", &[("error", e)]);
        state::tell(host, op, line);
    }
    if result.is_ok() && !open {
        // The menu closed while the move was on its way: its own line, as `close` writes for a whole menu.
        let actor = Actor::player(host, op);
        let what = match ctx.m.kind {
            Kind::Player => "inventory",
            Kind::Ender => "ender chest",
        };
        let item = ctx.m.item.strip_prefix("minecraft:").unwrap_or(&ctx.m.item);
        let change = if ctx.m.take {
            format!("took {} {item}", ctx.m.count)
        } else {
            format!("put {} {item}", ctx.m.count)
        };
        let line = format!(
            "{} edited {}'s {what}: {}",
            actor.name, ctx.target_name, change
        );
        let _ = state::record(
            &actor,
            "invsee-summary",
            Some((ctx.m.target, &ctx.target_name)),
            &change,
        );
        state::notify(
            host,
            perm::INVSEE,
            Some(op),
            "invsee-summary",
            &[("line", &line)],
        );
    }
    if let (true, Some(chain)) = (open, chain) {
        let (target, kind) = (ctx.m.target, ctx.m.kind);
        read_at(host, op, target, kind, move |h, read| {
            if state::with(|s| s.invsee_chain.get(&op) == Some(&chain)) != Some(true) {
                return;
            }
            let changed = with_view(h, |invsee, _| {
                invsee.refresh(op, &mut Preloaded(Some(read)))
            });
            if changed == Some(true) {
                let items = cells(h, op);
                menu::set_items(h, op, items);
            }
        });
    }
}

/// A click in an `/invsee` menu: true when it was one.
pub fn clicked(host: &mut dyn ServerHost, viewer: u128, window: i32, slot: i32, mode: i32) -> bool {
    if window_of(viewer) != Some(window) {
        return false;
    }
    if !matches!(mode, 0 | 1) {
        return true;
    }
    let actor = Actor::player(host, viewer);
    // The permission may have gone since it opened.
    let node = match state::with(|s| s.invsee.views.get(&viewer).map(|v| v.kind)).flatten() {
        Some(Kind::Ender) => perm::ENDERSEE,
        _ => perm::INVSEE,
    };
    if !perm::has(host, viewer, node) {
        host.close_menu(viewer);
        return true;
    }
    let target = state::with(|s| {
        s.invsee
            .views
            .get(&viewer)
            .map(|v| (v.target, v.name.clone()))
    })
    .flatten();
    let Some((target, name)) = target else {
        return true;
    };
    // Nor may their rank have fallen to the target's or below since it opened.
    if viewer != target && !actor.may_act_on(host, target) {
        host.close_menu(viewer);
        return true;
    }
    // The last move is still on its way (it crosses regions, or its expiry has not flushed it): nothing else moves.
    if state::with(|s| s.invsee_busy.contains(&viewer)) == Some(true) {
        return true;
    }
    let own = menu::inventory_slot(invsee::SIZE, slot);
    let own_stack = own.and_then(|i| {
        let player = host.player(viewer)?;
        let stack = player
            .inventory_slots(host)?
            .into_iter()
            .find(|(n, _)| *n as usize == i)?
            .1;
        (!is_kit(&stack)).then(|| (i, held(host, stack)))
    });
    let click = match own {
        // Your own stack, never a kit item.
        Some(i) => match own_stack {
            Some((_, stack)) => state::with(|s| s.invsee.plan_own(viewer, i, &stack))
                .flatten()
                .map_or(Click::Nothing, Click::Move),
            None => Click::Nothing,
        },
        None => match usize::try_from(slot) {
            Ok(m) if m < invsee::SIZE => {
                state::with(|s| s.invsee.plan_menu(viewer, m)).unwrap_or(Click::Nothing)
            }
            _ => Click::Nothing,
        },
    };
    match click {
        Click::Nothing => {
            let items = cells(host, viewer);
            menu::set_items(host, viewer, items);
        }
        Click::Close => {
            close(host, viewer);
            host.close_menu(viewer);
        }
        Click::Move(plan) => {
            // Each move is in the log before it is made; one the log refuses isn't made.
            let action = if plan.m.take {
                "invsee-take"
            } else {
                "invsee-put"
            };
            let detail = format!("{} {}", plan.m.count, plan.m.item);
            if let Err(error) = state::record(&actor, action, Some((target, &name)), &detail) {
                let line = state::message("invsee-nothing-moved", &[("error", &error)]);
                state::tell(host, viewer, line);
                return true;
            }
            state::with(|s| {
                s.invsee_busy.insert(viewer);
            });
            let ctx = Ctx {
                m: plan.m.clone(),
                target_name: name.clone(),
            };
            execute(host, viewer, plan, ctx);
        }
    }
    true
}

/// An `/invsee` menu closed: true when it was one.
pub fn closed(host: &mut dyn ServerHost, viewer: u128, window: i32) -> bool {
    if window_of(viewer) != Some(window) {
        return false;
    }
    close(host, viewer);
    true
}

/// The viewer left with a menu open: its summary is written, and whatever was waiting on it (its refresh
/// chain, a move still on its way) is let go - the move's own expiry gives its stack back or writes it owed.
pub fn left(host: &mut dyn ServerHost, viewer: u128) {
    state::with(|s| {
        s.invsee_pending.retain(|p| p.0 != viewer);
        s.invsee_chain.remove(&viewer);
        s.invsee_busy.remove(&viewer);
    });
    close(host, viewer);
}
