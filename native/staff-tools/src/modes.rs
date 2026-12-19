//! Staff mode in the game: the inventory behind `staffmode.rs`, `/staffmode`, the kit's right
//! clicks, and handing back what a held player threw.

use mod_api::{Compound, HostTransaction, ItemStack, PlayerRef, ServerHost, Tag};

use crate::invsee::Kind;
use crate::staffmode::{Bag, Joined, MARK, SLOTS, Tool};
use crate::state::{self, Actor, message, record, tell};
use crate::{actions, invsee_glue, menu, nbt_codec, perm, store};

const MAIN: usize = 36;
/// Ticks within which a second kit use is the same click.
const KIT_GAP: u64 = 4;

fn read_slots(host: &dyn ServerHost, uuid: u128) -> Result<Vec<Option<ItemStack>>, String> {
    let held = host
        .player(uuid)
        .and_then(|p| p.inventory_slots(host))
        .ok_or("the inventory can't be read")?;
    let mut slots = vec![None; SLOTS];
    for (slot, stack) in held {
        if let Some(cell) = slots.get_mut(slot as usize) {
            *cell = Some(stack);
        }
    }
    Ok(slots)
}

/// Writes the slots that differ, all or none.
fn write_slots(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    slots: &[Option<ItemStack>],
) -> Result<(), String> {
    let before = read_slots(host, player.uuid())?;
    host.transaction(|host, _| {
        for (slot, (old, new)) in before.iter().zip(slots).enumerate() {
            if old != new {
                player
                    .set_inventory_slot(host, slot as u32, new.clone())
                    .map_err(|e| format!("slot {slot}: {e:?}"))?;
            }
        }
        Ok(())
    })
}

/// Puts a stack in the player's inventory (their held slot first), and drops what doesn't fit.
pub fn give(host: &mut dyn ServerHost, uuid: u128, mut stack: ItemStack) {
    // A kit item is never handed back nor dropped into the world: `restock` makes it again.
    if is_kit(&stack) {
        return;
    }
    let Some(player) = host.player(uuid) else {
        return;
    };
    if let Ok(mut slots) = read_slots(host, uuid) {
        let selected = player.selected_slot(host).unwrap_or(0);
        let max = host.max_stack_size(stack.item()).unwrap_or(64);
        let order = || std::iter::once(selected).chain((0..MAIN).filter(move |&i| i != selected));
        let mut left = stack.count();
        for i in order() {
            if let Some(held) = &mut slots[i]
                && held.is_stackable_with(&stack)
                && held.count() < max
            {
                let n = left.min(max - held.count());
                if held.set_count(held.count() + n).is_ok() {
                    left -= n;
                }
            }
            if left == 0 {
                break;
            }
        }
        if left > 0
            && let Some(empty) = order().find(|&i| slots[i].is_none())
        {
            let mut part = stack.clone();
            if part.set_count(left).is_ok() {
                slots[empty] = Some(part);
                left = 0;
            }
        }
        if write_slots(host, player, &slots).is_ok()
            && (left == 0 || stack.set_count(left).is_err())
        {
            return;
        }
    }
    let refused = player.drop_stack(host, stack, true);
    if !matches!(refused, Ok(None)) {
        eprintln!("[staff-tools] a stack of {uuid:032x} couldn't be handed back: {refused:?}");
    }
}

/// A stack as staff mode saves it. With the `ledger` feature (an engine with the anti-dupe
/// ledger's mod API) it keeps the stack's identity, so the ledger sees the same items go and come
/// back instead of items lost and new ones made. Files saved either way read with both.
#[cfg(feature = "ledger")]
pub(crate) fn saved_nbt(stack: &ItemStack, host: &dyn ServerHost) -> Option<Compound> {
    stack.to_saved_nbt(host)
}
#[cfg(not(feature = "ledger"))]
pub(crate) fn saved_nbt(stack: &ItemStack, host: &dyn ServerHost) -> Option<Compound> {
    stack.to_nbt(host)
}
#[cfg(feature = "ledger")]
pub(crate) fn from_saved_nbt(host: &dyn ServerHost, tag: &Compound) -> Option<ItemStack> {
    ItemStack::from_saved_nbt(host, tag)
}
#[cfg(not(feature = "ledger"))]
pub(crate) fn from_saved_nbt(host: &dyn ServerHost, tag: &Compound) -> Option<ItemStack> {
    ItemStack::from_nbt(host, tag)
}

struct HostBag<'a> {
    host: &'a mut dyn ServerHost,
    uuid: u128,
}

impl Bag for HostBag<'_> {
    type Stack = ItemStack;

    fn read(&mut self) -> Result<Vec<Option<ItemStack>>, String> {
        read_slots(self.host, self.uuid)
    }

    fn write(&mut self, slots: &[Option<ItemStack>]) -> Result<(), String> {
        let player = self.host.player(self.uuid).ok_or("the player is gone")?;
        write_slots(self.host, player, slots)
    }

    fn encode(&mut self, stack: &ItemStack) -> Option<String> {
        let tag = Tag::Compound(saved_nbt(stack, self.host)?);
        let bytes = nbt_codec::write_network(&tag)?;
        Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }

    fn decode(&mut self, saved: &str) -> Option<ItemStack> {
        if !saved.is_ascii() || !saved.len().is_multiple_of(2) {
            return None;
        }
        let bytes = (0..saved.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&saved[i..i + 2], 16).ok())
            .collect::<Option<Vec<u8>>>()?;
        match nbt_codec::read_network(&bytes)? {
            Tag::Compound(tag) => from_saved_nbt(self.host, &tag),
            _ => None,
        }
    }

    fn kit(&mut self, tool: Tool) -> Option<ItemStack> {
        let name = message(&format!("kit-{}", tool.id()), &[]);
        let lore = [message(&format!("kit-{}-lore", tool.id()), &[])];
        let mut stack = menu::named(self.host, tool.item(), name, &lore)?;
        let mut mark = Compound::new();
        mark.insert(MARK.into(), Tag::String(tool.id().into()));
        let mut patch = Compound::new();
        patch.insert("minecraft:custom_data".into(), Tag::Compound(mark));
        stack.apply_components(&patch).ok()?;
        Some(stack)
    }

    fn is_kit(&self, stack: &ItemStack) -> bool {
        is_kit(stack)
    }

    fn give(&mut self, stack: ItemStack) {
        give(self.host, self.uuid, stack);
    }
}

/// The kit item `stack` is, by its mark.
pub fn tool_of(stack: &ItemStack) -> Option<Tool> {
    kit_mark(stack, Tool::from_id).flatten()
}

pub fn is_kit(stack: &ItemStack) -> bool {
    kit_mark(stack, crate::staffmode::is_kit_mark).unwrap_or(false)
}

fn kit_mark<T>(stack: &ItemStack, read: impl FnOnce(&str) -> T) -> Option<T> {
    let components = stack.components()?;
    let Tag::Compound(data) = components.as_nbt().get(&"minecraft:custom_data".into())? else {
        return None;
    };
    match data.get(&MARK.into())? {
        Tag::String(id) => Some(read(&id.to_string_lossy())),
        _ => None,
    }
}

/// Lets staff mode's player fly (`on`), or puts back the flight their game mode gives.
pub fn set_flight(host: &mut dyn ServerHost, uuid: u128, on: bool) {
    let Some(player) = host.player(uuid) else {
        return;
    };
    let Some(mut abilities) = player.abilities(host) else {
        return;
    };
    let by_mode =
        player.is_creative(host).unwrap_or(false) || player.is_spectator(host).unwrap_or(false);
    abilities.may_fly = on || by_mode;
    if !abilities.may_fly {
        abilities.flying = false;
    }
    player.set_abilities(host, abilities);
}

/// A container block at `pos` shown as a read-only menu, so that opening it moves no lid and
/// plays no sound. False when nothing there is a container. `show` false only asks.
pub fn peek(host: &mut dyn ServerHost, viewer: u128, pos: [i32; 3], show: bool) -> bool {
    let Some(level) = host.player(viewer).and_then(|p| p.level(host)) else {
        return false;
    };
    let Some(items) = level.capability(host, &mod_api::ITEMS, pos, None) else {
        return false;
    };
    let size = items.size(host);
    if !(1..=54).contains(&size) {
        return false;
    }
    if show {
        let shown = (0..size)
            .map(|slot| {
                let resource = items.resource(host, slot)?;
                resource.to_stack(items.amount(host, slot))
            })
            .collect();
        menu::open_peek(host, viewer, shown, 1);
    }
    true
}

fn enter(host: &mut dyn ServerHost, actor: &Actor, uuid: u128) {
    // A mount's inventory isn't covered by `container_click`: off it, and any menu closed.
    actions::hold(host, uuid);
    let Some((modes, vanish)) = state::with(|s| {
        let vanish = s.config.staff_mode.vanish && !s.vanished(uuid);
        (s.modes.clone(), vanish)
    }) else {
        return;
    };
    let vanish = vanish && perm::has(host, uuid, perm::VANISH);
    let mut bag = HostBag { host, uuid };
    if let Err(error) = modes.enter(uuid, &actor.name, vanish, &mut bag) {
        return actor.answer(host, "mode-failed", &[("error", &error)]);
    }
    let original =
        crate::observer::saved(uuid).or_else(|| crate::observer::Original::capture(host, uuid));
    state::with(|s| {
        s.in_mode.insert(uuid);
        if let Some(original) = original {
            s.before_kit.insert(uuid, original);
        }
    });
    if vanish {
        actions::set_vanish(host, actor, uuid, &actor.name, true);
    }
    set_flight(host, uuid, true);
    actor.answer(host, "mode-on", &[]);
    let _ = record(actor, "staffmode-on", None, "");
}

/// Puts the real inventory back. On an error they stay in staff mode.
///
/// `appear` is for `/staffmode`: it also ends the vanish staff mode began. Leaving the server
/// doesn't, or the others would see them just as they go.
pub fn leave(host: &mut dyn ServerHost, actor: &Actor, uuid: u128, appear: bool) {
    let Some(modes) = state::with(|s| {
        s.in_mode.remove(&uuid);
        s.modes.clone()
    }) else {
        return;
    };
    host.close_menu(uuid);
    let saved = modes.leave(uuid, &mut HostBag { host, uuid });
    match saved {
        Ok(saved) => {
            let original = state::with(|s| s.before_kit.remove(&uuid)).flatten();
            // The observer return checks for a safe landing while kit flight is still active.
            let restored = appear
                && saved.vanished
                && actions::set_vanish(host, actor, uuid, &actor.name, false);
            if !restored {
                if let Some(original) = original {
                    original.end_kit_flight(host, uuid);
                } else {
                    set_flight(host, uuid, false);
                }
            }
            actor.answer(host, "mode-off", &[]);
            let _ = record(actor, "staffmode-off", None, "");
        }
        Err(error) => {
            state::with(|s| s.in_mode.insert(uuid));
            eprintln!("[staff-tools] {} stays in staff mode: {error}", actor.name);
            actor.answer(host, "mode-failed", &[("error", &error)]);
        }
    }
}

pub fn toggle(host: &mut dyn ServerHost, actor: &Actor) {
    let Some(uuid) = actor.uuid else {
        return actor.answer(host, "needs-player", &[]);
    };
    if state::with(|s| s.in_mode.contains(&uuid)) == Some(true) {
        leave(host, actor, uuid, true);
    } else {
        enter(host, actor, uuid);
    }
}

/// A player who joined with an inventory saved: after a crash, or a restart that didn't see
/// them leave. A dead or far player stays queued until their owning region restores them while
/// alive; failed restores are never dropped from the queue.
pub fn restore(host: &mut dyn ServerHost, uuid: u128) {
    let Some(player) = host.player(uuid) else {
        return;
    };
    if !state::is_local_player(host, player) {
        state::with(|s| s.restores.insert(uuid));
        return;
    }
    let alive = host
        .living(player.entity())
        .and_then(|l| l.health(host))
        .is_none_or(|health| health > 0.0);
    if !alive {
        state::with(|s| s.restores.insert(uuid));
        return;
    }
    let Some(modes) = state::with(|s| s.modes.clone()) else {
        return;
    };
    let actor = Actor::player(host, uuid);
    match modes.join(uuid, &mut HostBag { host, uuid }) {
        Ok(Joined::Nothing) => {
            state::with(|s| s.restores.remove(&uuid));
        }
        Ok(Joined::Restored) => {
            state::with(|s| s.restores.remove(&uuid));
            if state::with(|s| s.vanished(uuid)) != Some(true) {
                set_flight(host, uuid, false);
            }
            tell(host, uuid, message("mode-restored", &[]));
            let _ = record(&actor, "staffmode-restore", None, "after a restart");
        }
        Ok(Joined::Kept(saved)) => {
            state::with(|s| s.restores.remove(&uuid));
            eprintln!(
                "[staff-tools] {}'s player file is from before staff mode: kept; the saved copy is in staffmode/{}.{}.bak",
                actor.name,
                store::uuid_string(uuid),
                saved.at
            );
        }
        Err(error) => {
            // Keep queued so the next per-second tick in the player's region retries!
            state::with(|s| s.restores.insert(uuid));
            eprintln!(
                "[staff-tools] {}'s saved inventory wasn't restored: {error}",
                actor.name
            );
            tell(host, uuid, message("mode-failed", &[("error", &error)]));
        }
    }
}

/// A staff member died in staff mode: their saved inventory goes back at the next join whatever
/// they hold then.
pub fn died(uuid: u128) {
    let modes = state::with(|s| s.modes.clone());
    if let Some(Err(e)) = modes.map(|m| m.died(uuid)) {
        eprintln!("[staff-tools] {e}");
    }
}

/// The kit again, each missing tool in its own slot when that is empty: after a respawn emptied
/// a staff member's inventory, or a tossed kit item was destroyed.
pub fn restock(host: &mut dyn ServerHost, uuid: u128) {
    let Ok(mut slots) = read_slots(host, uuid) else {
        return;
    };
    let held: Vec<Tool> = slots.iter().flatten().filter_map(tool_of).collect();
    let mut bag = HostBag { host, uuid };
    let mut changed = false;
    for (slot, tool) in Tool::ALL.into_iter().enumerate() {
        if slots[slot].is_none() && !held.contains(&tool) {
            slots[slot] = bag.kit(tool);
            changed = true;
        }
    }
    if changed && let Err(e) = bag.write(&slots) {
        eprintln!("[staff-tools] the staff kit wasn't given back: {e}");
    }
}

/// A right click with a kit item, on a player or on nothing in particular.
pub fn use_tool(host: &mut dyn ServerHost, uuid: u128, tool: Tool, target: Option<u128>) {
    // The game doesn't tell the mods of a click on another player (`entity_interact` never
    // names one), so who the freeze and inventory items aim at is found from where the player
    // looks.
    let target = match (tool, target) {
        (Tool::Freeze | Tool::Invsee, None) => match looked_at(host, uuid) {
            Some(found) => Some(found),
            None => return,
        },
        (_, target) => target,
    };
    let fresh = state::with(|s| {
        let now = s.ticks;
        let before = s.kit_used.insert(uuid, now);
        before.is_none_or(|t| now >= t + KIT_GAP)
    });
    if fresh != Some(true) {
        return;
    }
    let actor = Actor::player(host, uuid);
    // A frozen staff member's kit is as frozen as their hands (the teleport would free them).
    if state::with(|s| s.frozen(uuid)) == Some(true) {
        return actor.answer(host, "frozen-command", &[]);
    }
    let node = match tool {
        Tool::Vanish => perm::VANISH,
        Tool::Freeze => perm::FREEZE,
        Tool::Invsee => perm::INVSEE,
        Tool::Teleport => perm::MODE,
    };
    if !perm::has(host, uuid, node) {
        return actor.answer(host, "no-permission", &[]);
    }
    match (tool, target) {
        (Tool::Vanish, _) => actions::vanish_command(host, &actor, false),
        (Tool::Freeze, Some(target)) => {
            let name = state::name_of(host, target);
            let frozen = state::with(|s| s.frozen(target)).unwrap_or(false);
            actions::set_frozen(host, &actor, target, &name, !frozen);
        }
        (Tool::Invsee, Some(target)) => {
            let name = state::name_of(host, target);
            invsee_glue::ask(host, &actor, target, &name, Kind::Player);
        }
        (Tool::Teleport, _) => random_teleport(host, &actor, uuid),
        _ => {}
    }
}

/// How far a kit item reaches for a player.
const REACH: f64 = 5.0;

/// The nearest other player in `uuid`'s line of sight within [`REACH`]: their eye along the
/// look direction against each player's box.
fn looked_at(host: &mut dyn ServerHost, uuid: u128) -> Option<u128> {
    let me = host.player(uuid)?;
    let [x, y, z] = me.entity().position(host)?;
    let [yaw, pitch] = me.entity().rotation(host)?;
    let level = me.dimension(host).map(|d| d.to_string());
    let (yaw, pitch) = (f64::from(yaw).to_radians(), f64::from(pitch).to_radians());
    let origin = [x, y + 1.62, z];
    let dir = [
        -yaw.sin() * pitch.cos(),
        -pitch.sin(),
        yaw.cos() * pitch.cos(),
    ];
    let mut best: Option<(f64, u128)> = None;
    for other in host.players().server_players() {
        if other.uuid() == uuid || other.dimension(host).map(|d| d.to_string()) != level {
            continue;
        }
        let Some([px, py, pz]) = other.entity().position(host) else {
            continue;
        };
        let min = [px - 0.4, py - 0.1, pz - 0.4];
        let max = [px + 0.4, py + 1.9, pz + 0.4];
        let (mut near, mut far) = (0.0_f64, REACH);
        for axis in 0..3 {
            if dir[axis].abs() < 1e-9 {
                if origin[axis] < min[axis] || origin[axis] > max[axis] {
                    far = -1.0;
                }
                continue;
            }
            let (a, b) = (
                (min[axis] - origin[axis]) / dir[axis],
                (max[axis] - origin[axis]) / dir[axis],
            );
            near = near.max(a.min(b));
            far = far.min(a.max(b));
        }
        if near <= far && best.is_none_or(|(t, _)| near < t) {
            best = Some((near, other.uuid()));
        }
    }
    best.map(|(_, found)| found)
}

/// The player visited longest ago; never-visited players come first, ties broken by `tiebreak`.
fn least_recent(
    others: &[u128],
    seen: &std::collections::HashMap<u128, u64>,
    tiebreak: usize,
) -> u128 {
    let oldest = others
        .iter()
        .map(|u| seen.get(u).copied().unwrap_or(0))
        .min()
        .unwrap_or(0);
    let pool: Vec<u128> = others
        .iter()
        .copied()
        .filter(|u| seen.get(u).copied().unwrap_or(0) == oldest)
        .collect();
    pool[tiebreak % pool.len()]
}

fn random_teleport(host: &mut dyn ServerHost, actor: &Actor, uuid: u128) {
    let others: Vec<u128> = host
        .players()
        .server_players()
        .iter()
        .map(|p| p.uuid())
        .filter(|&u| u != uuid)
        .collect();
    if others.is_empty() {
        return actor.answer(host, "teleport-nobody", &[]);
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() as usize);
    let Some(target) =
        state::with(|s| least_recent(&others, s.teleport_visits.entry(uuid).or_default(), nanos))
    else {
        return;
    };
    let line = format!(
        "tp {} {}",
        store::uuid_string(uuid),
        store::uuid_string(target)
    );
    if host.commands().run_command(&line) {
        state::with(|s| {
            let seen = s.teleport_visits.entry(uuid).or_default();
            let stamp = seen.values().max().map_or(1, |m| m + 1);
            seen.insert(target, stamp);
        });
        let name = state::name_of(host, target);
        actor.answer(host, "teleport-done", &[("player", &name)]);
        let _ = record(actor, "random-teleport", Some((target, &name)), "");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_teleport_visits_everyone_before_repeating() {
        let others = [1u128, 2, 3];
        let mut seen = std::collections::HashMap::new();
        let mut order = Vec::new();
        for (i, tiebreak) in [7usize, 0, 5, 2].into_iter().enumerate() {
            let t = least_recent(&others, &seen, tiebreak);
            seen.insert(t, i as u64 + 1);
            order.push(t);
        }
        let mut first = order[..3].to_vec();
        first.sort();
        assert_eq!(first, [1, 2, 3]);
        assert_eq!(
            order[3], order[0],
            "the one seen longest ago comes round again"
        );
    }
    use mod_api::__private::game::{BackendMutRefOf, BackendRefOf};
    use mod_api::__private::parts_installation::{item_key, item_key_slot};
    use mod_api::prelude::{
        ItemsHost, KeysBackend, LivingHost, ModStateServerHost, PlayersBackend, PlayersBackendMut,
        PlayersClientBackend, PlayersHost, PlayersServerHost,
    };
    use mod_api::testing::FakeHost;
    use mod_api::{
        Backend, BackendMut, BackendMutRef, BackendRef, DimensionKey, EntityRef, Host, Identifier,
        ItemKey, LevelRef, PlayerAbilities, PlayerDataRefusal, Text, TextFormError,
        TransactionSeal, WorldEpoch,
    };

    #[test]
    fn failed_teleport_leaves_the_new_player_first_in_line() {
        let _serial = state::test_serial();
        let dir = store::scratch("teleport-retry");
        state::set(Some(state::State::open(
            &dir,
            None,
            Default::default(),
            Default::default(),
        )));
        let mut host = FakeHost::new();
        let level = host.level.level();
        let actor = Actor {
            uuid: Some(10),
            name: "Staff".into(),
            bypass: false,
        };
        let tp = |target| {
            format!(
                "tp {} {}",
                store::uuid_string(10),
                store::uuid_string(target)
            )
        };
        host.players.join(20, 2, level);
        host.commands.known(&tp(20));
        random_teleport(&mut host, &actor, 10);

        // The new player's first teleport fails. They must still be next when it succeeds.
        host.players.join(30, 3, level);
        random_teleport(&mut host, &actor, 10);
        host.commands.known(&tp(30));
        random_teleport(&mut host, &actor, 10);

        let rows = state::with(|s| s.log.page(Some(10), 1).rows).unwrap();
        let targets: Vec<_> = rows.iter().map(|row| row.target_name.as_str()).collect();
        assert_eq!(targets, ["Player3", "Player2"]);
        state::set(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct RestoreHost {
        fake: FakeHost,
        uuid: u128,
        mode: mod_api::GameMode,
        position: [f64; 3],
        hidden: bool,
        operator: bool,
        blocked: bool,
        chunk_loaded: bool,
        local: bool,
        fail_write: bool,
        slots: Vec<Option<ItemStack>>,
        abilities: PlayerAbilities,
        told: Vec<Text>,
    }

    impl RestoreHost {
        fn new(uuid: u128, local: bool) -> Self {
            Self {
                fake: FakeHost::new(),
                uuid,
                mode: mod_api::GameMode::Adventure,
                position: [0.5, 64.0, 0.5],
                hidden: false,
                operator: true,
                blocked: false,
                chunk_loaded: true,
                local,
                fail_write: false,
                slots: vec![None; SLOTS],
                abilities: PlayerAbilities::from(mod_api::__private::built::PlayerAbilities {
                    invulnerable: false,
                    flying: false,
                    may_fly: false,
                    instabuild: false,
                    may_build: true,
                    fly_speed: 0.05,
                    walk_speed: 0.1,
                }),
                told: Vec::new(),
            }
        }
        fn player_ref(&self) -> PlayerRef {
            mod_api::__private::game::player_ref(EntityRef::new(WorldEpoch::new(1), 1), self.uuid)
        }
    }

    impl Host for RestoreHost {
        fn backend(&self) -> Option<BackendRef<'_>> {
            Some(BackendRef::of(self))
        }
    }
    impl PlayersHost for RestoreHost {
        fn player(&self, uuid: u128) -> Option<PlayerRef> {
            (uuid == self.uuid).then(|| self.player_ref())
        }
    }
    impl ItemsHost for RestoreHost {
        fn item_key(&self, id: &Identifier) -> Option<ItemKey> {
            match id.to_string().as_str() {
                "minecraft:diamond" => Some(item_key(1)),
                _ => None,
            }
        }
    }
    impl LivingHost for RestoreHost {
        fn living(&self, _entity: EntityRef) -> Option<mod_api::LivingRef> {
            None
        }
    }
    impl mod_api::prelude::BlockStatesHost for RestoreHost {
        fn block_state_string(&self, state: mod_api::BlockState) -> Option<String> {
            use mod_api::__private::parts_installation::block_key;
            let air = mod_api::BlockStateRecord::new(block_key(1), 0);
            Some(
                if state == air.into() {
                    "minecraft:air"
                } else {
                    "minecraft:stone"
                }
                .into(),
            )
        }
    }
    mod_api::impl_host_areas!(RestoreHost, except(items, living, players, block_states));

    impl ServerHost for RestoreHost {
        fn backend_mut(&mut self) -> Option<BackendMutRef<'_>> {
            Some(BackendMutRef::of(self))
        }
    }
    impl PlayersServerHost for RestoreHost {
        fn operator_level(&self, _uuid: u128) -> Option<u8> {
            Some(if self.operator { 4 } else { 0 })
        }
        fn permission_query(
            &mut self,
            _: &mod_api::PermissionNode,
            _: u128,
            _: &[mod_api::PermissionContext],
        ) -> Result<mod_api::PermissionValue, mod_api::PermissionError> {
            Err(mod_api::PermissionError::NotInitialized)
        }
    }
    impl ModStateServerHost for RestoreHost {
        fn transaction_open(&mut self) -> TransactionSeal {
            self.fake.transaction_open()
        }
        fn transaction_close(&mut self, seal: &TransactionSeal, commit: bool) {
            self.fake.transaction_close(seal, commit);
        }
    }
    impl mod_api::prelude::MenusServerHost for RestoreHost {
        fn close_menu(&mut self, _: u128) {}
    }
    impl mod_api::prelude::ServicesServerHost for RestoreHost {
        fn players(&self) -> &dyn mod_api::Players {
            self.fake.players()
        }
    }
    mod_api::impl_server_host_areas!(RestoreHost, except(mod_state, players, menus, services));

    impl Backend for RestoreHost {}
    impl KeysBackend for RestoreHost {
        fn item_key_id(&self, key: ItemKey) -> String {
            match item_key_slot(key) {
                1 => "minecraft:diamond".into(),
                _ => "minecraft:stone".into(),
            }
        }
    }
    impl PlayersClientBackend for RestoreHost {}
    impl mod_api::prelude::EntitiesBackend for RestoreHost {
        fn entity_max_air_supply(&self, _: EntityRef) -> Option<i32> {
            None
        }
        fn entity_vehicle(&self, _: EntityRef) -> Option<EntityRef> {
            None
        }
        fn entity_position(&self, _: EntityRef) -> Option<[f64; 3]> {
            Some(self.position)
        }
    }
    impl mod_api::prelude::EntitiesBackendMut for RestoreHost {
        fn entity_clear_fire(&mut self, _: EntityRef) -> bool {
            true
        }
        fn entity_teleport_to(&mut self, _: EntityRef, pos: [f64; 3], _: Option<[f32; 2]>) -> bool {
            self.position = pos;
            true
        }
    }
    impl mod_api::prelude::LevelsBackend for RestoreHost {
        fn level_has_collisions(&self, _: LevelRef, bounds: [f64; 6]) -> Option<bool> {
            Some(self.blocked || bounds[1] < 64.0)
        }
        fn level_is_loaded(&self, _: LevelRef, _: [i32; 3]) -> bool {
            self.local && self.chunk_loaded
        }
        fn level_block_state(&self, _: LevelRef, pos: [i32; 3]) -> Option<mod_api::BlockState> {
            use mod_api::__private::parts_installation::block_key;
            Some(mod_api::BlockStateRecord::new(block_key(u32::from(pos[1] >= 64)), 0).into())
        }
    }
    impl mod_api::prelude::BlockStatesBackend for RestoreHost {}
    impl PlayersBackend for RestoreHost {
        fn player_dimension(&self, _: PlayerRef) -> Option<Identifier> {
            Identifier::parse("minecraft:overworld").ok()
        }
        fn player_container_menu(&self, _: PlayerRef) -> Option<mod_api::MenuRef> {
            None
        }
        fn player_game_mode(&self, _: PlayerRef) -> Option<mod_api::GameMode> {
            Some(self.mode)
        }
        fn player_name(&self, _player: PlayerRef) -> Option<String> {
            Some("Staffer".into())
        }
        fn player_level(&self, _player: PlayerRef) -> Option<LevelRef> {
            Some(LevelRef::new(WorldEpoch::new(1), DimensionKey::OVERWORLD))
        }
        fn player_inventory_slots(&self, _player: PlayerRef) -> Option<Vec<(u32, ItemStack)>> {
            if !self.local {
                return None;
            }
            Some(
                self.slots
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| s.clone().map(|s| (i as u32, s)))
                    .collect(),
            )
        }
        fn player_abilities(&self, _player: PlayerRef) -> Option<PlayerAbilities> {
            self.local.then_some(self.abilities)
        }
        fn player_is_creative(&self, _player: PlayerRef) -> Option<bool> {
            Some(false)
        }
        fn player_is_spectator(&self, _player: PlayerRef) -> Option<bool> {
            Some(self.mode == mod_api::GameMode::Spectator)
        }
    }
    mod_api::impl_backend_areas!(
        RestoreHost,
        except(keys, players, entities, levels, block_states)
    );

    impl BackendMut for RestoreHost {}
    impl PlayersBackendMut for RestoreHost {
        fn player_set_sleep_ignored(&mut self, _: PlayerRef, _: bool) -> bool {
            true
        }
        fn player_action_bar(&mut self, _: PlayerRef, _: Text) -> Result<bool, TextFormError> {
            Ok(true)
        }
        fn player_hide_node(
            &mut self,
            _: PlayerRef,
            node: Option<&mod_api::PermissionNode>,
        ) -> bool {
            self.hidden = node.is_some();
            true
        }
        fn player_set_game_mode(&mut self, _: PlayerRef, mode: mod_api::GameMode) -> bool {
            self.mode = mode;
            self.abilities.flying = mode == mod_api::GameMode::Spectator;
            self.abilities.may_fly = self.abilities.flying || mode == mod_api::GameMode::Creative;
            true
        }
        fn player_tell(&mut self, _player: PlayerRef, line: Text) -> Result<bool, TextFormError> {
            self.told.push(line);
            Ok(true)
        }
        fn player_set_abilities(&mut self, _player: PlayerRef, abilities: PlayerAbilities) -> bool {
            if !self.local {
                return false;
            }
            self.abilities = abilities;
            true
        }
        fn player_set_inventory_slot(
            &mut self,
            _player: PlayerRef,
            slot: u32,
            stack: Option<ItemStack>,
        ) -> Result<(), PlayerDataRefusal> {
            if !self.local || self.fail_write {
                return Err(PlayerDataRefusal::Stale);
            }
            self.slots[slot as usize] = stack;
            Ok(())
        }
    }
    mod_api::impl_backend_mut_areas!(RestoreHost, except(players, entities));

    #[test]
    fn double_sneak_keeps_flight_mode_and_inventory() {
        use mod_api::GameMode::Survival;
        use mod_api::Hooks;
        let _phase = mod_api::__private::PhaseOwner::scope(mod_api::__private::ModPhase::World);
        let _serial = state::test_serial();
        let dir = store::scratch("vanish-sneak");
        state::set(Some(state::State::open(
            &dir,
            None,
            Default::default(),
            Default::default(),
        )));
        let mut host = RestoreHost::new(42, true);
        host.mode = Survival;
        let diamond = ItemStack::new(item_key(1), 8).unwrap();
        host.slots[0] = Some(diamond.clone());
        let actor = Actor::player(&host, 42);
        let original = host.abilities;
        let sneak = |host: &mut RestoreHost, tick, sneaking| {
            state::with(|s| s.ticks = tick);
            crate::Mod.player_toggle_sneak(
                host,
                &mut mod_api::PlayerToggleSneakEvent {
                    player: 42,
                    name: "Staffer",
                    sneaking,
                },
            );
        };
        sneak(&mut host, 1, true);
        sneak(&mut host, 2, false);
        actions::vanish_command(&mut host, &actor, false);
        assert!(host.hidden && host.abilities.may_fly && !crate::held(42));
        assert_eq!(host.mode, Survival);
        host.abilities.flying = true;
        host.position[1] = 92.5;
        sneak(&mut host, 3, true);
        sneak(&mut host, 4, false);
        sneak(&mut host, 5, true);
        assert_eq!(host.mode, Survival);
        assert!(host.hidden && host.abilities.flying && host.abilities.may_fly && !crate::held(42));
        assert_eq!(host.position[1], 92.5);
        assert_eq!(host.slots[0], Some(diamond));
        actions::vanish_command(&mut host, &actor, false);
        assert_eq!(host.position[1], 64.0);
        assert_eq!(host.abilities, original);
        assert!(!host.hidden);
        state::set(None);
    }

    #[test]
    fn manual_gamemode_changes_win_while_vanished_and_when_appearing() {
        use mod_api::GameMode::{Adventure, Creative, Spectator};
        use mod_api::Hooks;
        let _phase = mod_api::__private::PhaseOwner::scope(mod_api::__private::ModPhase::World);
        let _serial = state::test_serial();
        let dir = store::scratch("vanish-manual-mode");
        state::set(Some(state::State::open(
            &dir,
            None,
            Default::default(),
            Default::default(),
        )));
        let mut host = RestoreHost::new(42, true);
        let actor = Actor::player(&host, 42);
        let player = host.player_ref();
        let change = |host: &mut RestoreHost, to, cause| {
            let from = host.mode;
            assert!(player.set_game_mode(host, to));
            crate::Mod.player_game_mode_cause(
                host,
                &mut mod_api::PlayerGameModeCauseEvent {
                    player: 42,
                    name: "Staffer",
                    from,
                    to,
                    cause,
                },
            );
            crate::observer::maintain(host, player);
            assert_eq!(host.mode, to);
            assert!(host.hidden && host.abilities.may_fly);
            assert_eq!(crate::held(42), to == Spectator);
        };
        actions::vanish_command(&mut host, &actor, false);
        change(&mut host, Spectator, "command");
        change(&mut host, Adventure, "switcher");
        assert!(host.player_ref().set_game_mode(&mut host, Spectator));
        assert_eq!(host.mode, Spectator);
        change(&mut host, Creative, "switcher");
        actions::vanish_command(&mut host, &actor, false);
        assert_eq!(host.mode, Creative);
        assert!(!host.hidden && host.abilities.may_fly);
        state::set(None);
    }

    #[test]
    fn losing_vanish_reveals_a_trapped_observer_and_retries_the_landing_after_restart() {
        use mod_api::GameMode::{Adventure, Spectator};
        let _phase = mod_api::__private::PhaseOwner::scope(mod_api::__private::ModPhase::World);
        let _serial = state::test_serial();
        let dir = store::scratch("observer-revoked");
        let load = || {
            state::set(Some(state::State::open(
                &dir,
                None,
                Default::default(),
                Default::default(),
            )))
        };
        load();
        let mut host = RestoreHost::new(42, true);
        let original = host.abilities;
        let actor = Actor::player(&host, 42);
        actions::vanish_command(&mut host, &actor, false);
        let player = host.player_ref();
        assert!(player.set_game_mode(&mut host, Spectator));
        crate::observer::maintain(&mut host, player);
        assert!(host.hidden && crate::held(42));

        host.operator = false;
        host.blocked = true;
        host.position[1] = 62.0;
        actions::drop_lost_powers(&mut host, 42);
        assert!(!host.hidden && !crate::held(42));
        assert_eq!(state::with(|s| s.vanished(42)), Some(false));
        assert_eq!(host.mode, Spectator);

        load();
        assert_eq!(state::with(|s| s.vanished(42)), Some(false));
        host.blocked = false;
        actions::drop_lost_powers(&mut host, 42);
        assert_eq!(host.position, [0.5, 64.0, 0.5]);
        assert_eq!(host.mode, Adventure);
        assert_eq!(host.abilities, original);
        assert!(!host.hidden);
        state::set(None);
    }

    #[test]
    fn vanish_rejoins_in_normal_mode_unless_the_observer_is_trapped() {
        use mod_api::GameMode::{Adventure, Spectator};
        let _phase = mod_api::__private::PhaseOwner::scope(mod_api::__private::ModPhase::World);
        let _serial = state::test_serial();
        let dir = store::scratch("observer");
        let load = || {
            state::set(Some(state::State::open(
                &dir,
                None,
                Default::default(),
                Default::default(),
            )))
        };
        load();
        let mut host = RestoreHost::new(42, true);
        host.abilities.may_fly = true;
        host.abilities.fly_speed = 0.08;
        let original = host.abilities;
        let actor = Actor::player(&host, 42);
        actions::vanish_command(&mut host, &actor, false);
        assert_eq!(host.mode, Adventure);
        assert!(host.hidden && host.abilities.may_fly);
        assert!(host.player_ref().set_game_mode(&mut host, Spectator));
        assert!(host.hidden && host.abilities.flying);
        assert_eq!(host.mode, Spectator);
        load();
        state::with(|s| s.returning_on_join.insert(42));
        host.blocked = true;
        let player = host.player_ref();
        crate::observer::maintain(&mut host, player);
        assert_eq!(host.mode, Spectator);
        actions::vanish_command(&mut host, &actor, false);
        assert!(host.hidden);
        assert_eq!(host.mode, Spectator);
        host.blocked = false;
        host.position[1] = 62.0;
        crate::observer::maintain(&mut host, player);
        assert!(host.hidden);
        assert_eq!(host.position, [0.5, 64.0, 0.5]);
        assert_eq!(host.mode, Adventure);
        assert!(host.abilities.flying && host.abilities.may_fly);
        assert!(host.player_ref().set_game_mode(&mut host, Spectator));
        load();
        state::with(|s| s.returning_on_join.insert(42));
        host.chunk_loaded = false;
        crate::observer::maintain(&mut host, player);
        assert_eq!(host.mode, Spectator);
        host.chunk_loaded = true;
        crate::observer::maintain(&mut host, player);
        assert_eq!(host.mode, Adventure);
        actions::vanish_command(&mut host, &actor, false);
        assert!(!host.hidden);
        assert_eq!(host.mode, Adventure);
        assert_eq!(host.abilities, original);
        state::set(None);
    }

    #[test]
    fn staff_kit_flight_ends_with_the_kit_after_switching_between_modes() {
        use mod_api::GameMode::{Adventure, Spectator};
        let _phase = mod_api::__private::PhaseOwner::scope(mod_api::__private::ModPhase::World);
        let _serial = state::test_serial();
        let dir = store::scratch("observer-kit");
        state::set(Some(state::State::open(
            &dir,
            None,
            Default::default(),
            Default::default(),
        )));
        let mut host = RestoreHost::new(42, true);
        let actor = Actor::player(&host, 42);
        let original = host.abilities;
        toggle(&mut host, &actor);
        assert_eq!(host.mode, Adventure);
        assert!(host.hidden && host.abilities.may_fly);
        assert!(host.slots[4].is_none());
        assert!(host.player_ref().set_game_mode(&mut host, Spectator));
        assert_eq!(host.mode, Spectator);
        toggle(&mut host, &actor);
        assert_eq!(host.mode, Adventure);
        assert!(!host.hidden);
        assert_eq!(host.abilities, original);

        // Closing the kit while flying in Interact must land before revoking flight.
        let leave_in_flight = |host: &mut RestoreHost, height| {
            toggle(host, &actor);
            host.abilities.flying = true;
            host.position[1] = height;
            toggle(host, &actor);
        };
        leave_in_flight(&mut host, 76.0);
        assert_eq!(host.position[1], 64.0);
        assert_eq!(host.mode, Adventure);
        assert!(!host.hidden);
        assert_eq!(host.abilities, original);

        leave_in_flight(&mut host, 130.0);
        assert!(host.hidden && host.abilities.flying);
        assert_eq!(host.mode, Adventure);

        // This time the kit inherits a vanish and must keep it after landing.
        host.position[1] = 64.0;
        leave_in_flight(&mut host, 76.0);
        assert!(host.hidden && host.abilities.flying);
        assert_eq!(host.mode, Adventure);
        actions::vanish_command(&mut host, &actor, false);
        assert_eq!(host.position[1], 64.0);
        assert_eq!(host.abilities, original);
        state::set(None);
    }

    #[test]
    fn restore_stays_queued_on_far_or_failed_attempt_until_local_restore_succeeds() {
        let _serial = state::test_serial();
        let dir =
            std::env::temp_dir().join(format!("staff-tools-restore-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        state::set(Some(state::State::open(
            &dir,
            None,
            Default::default(),
            Default::default(),
        )));

        let uuid = 42u128;
        let mut local = RestoreHost::new(uuid, true);
        let diamond = ItemStack::new(item_key(1), 8).unwrap();
        local.slots[0] = Some(diamond.clone());
        local.abilities.may_fly = true;
        local.abilities.flying = true;

        // Save a staff-mode backup (as if the server crashed while the staffer was in staff mode).
        let modes = state::with(|s| s.modes.clone()).unwrap();
        modes
            .enter(
                uuid,
                "Staffer",
                false,
                &mut HostBag {
                    host: &mut local,
                    uuid,
                },
            )
            .unwrap();
        assert_eq!(local.slots[0], None);

        // 1. Far host (e.g. global server_tick) must keep `uuid` in `restores` and NOT fail loudly.
        let mut far = RestoreHost::new(uuid, false);
        restore(&mut far, uuid);
        assert_eq!(state::with(|s| s.restores.contains(&uuid)), Some(true));
        assert!(
            far.told.is_empty(),
            "far host must silently defer to owning region"
        );

        // 2. Local host with a transient write error must KEEP `uuid` queued for retry!
        local.fail_write = true;
        restore(&mut local, uuid);
        assert_eq!(
            state::with(|s| s.restores.contains(&uuid)),
            Some(true),
            "failed restore must NOT be dropped from the restore queue"
        );

        // 3. Next local retry succeeds, restores inventory + disables flight, and removes from queue.
        local.fail_write = false;
        restore(&mut local, uuid);
        assert_eq!(state::with(|s| s.restores.contains(&uuid)), Some(false));
        assert_eq!(local.slots[0], Some(diamond));
        assert!(!local.abilities.may_fly);
        assert!(!local.abilities.flying);

        state::set(None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
