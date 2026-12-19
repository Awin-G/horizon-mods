//! Normal vanish keeps the hotbar. Observer is an explicit, temporary spectator switch.
//! Visibility is independent of the mode and stays in place during both transitions.
use mod_api::{GameMode, LevelRef, PlayerRef, ServerHost};
use serde::{Deserialize, Serialize};

use crate::state::{self, Actor};
use crate::{actions, modes};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Original {
    mode: i32,
    flying: bool,
    may_fly: bool,
    fly_speed: f32,
}

impl Original {
    pub fn capture(host: &dyn ServerHost, uuid: u128) -> Option<Self> {
        let player = host.player(uuid)?;
        let abilities = player.abilities(host)?;
        Some(Self {
            mode: player.game_mode(host)?.id(),
            flying: abilities.flying,
            may_fly: abilities.may_fly,
            fly_speed: abilities.fly_speed,
        })
    }

    pub fn restore_flight(self, host: &mut dyn ServerHost, player: PlayerRef) -> bool {
        let Some(mut abilities) = player.abilities(host) else {
            return false;
        };
        abilities.may_fly = self.may_fly;
        abilities.flying = self.flying;
        abilities.fly_speed = self.fly_speed;
        player.set_abilities(host, abilities)
    }

    pub fn end_kit_flight(self, host: &mut dyn ServerHost, uuid: u128) {
        let Some(player) = host.player(uuid) else {
            return;
        };
        if player.game_mode(host) == Some(GameMode::Spectator) {
            return;
        }
        if state::with(|s| s.vanished(uuid)) == Some(true) {
            return;
        }
        self.restore_flight(host, player);
    }

    #[cfg(test)]
    pub fn survival() -> Self {
        Self {
            mode: 0,
            flying: false,
            may_fly: false,
            fly_speed: 0.05,
        }
    }
}

pub fn saved(uuid: u128) -> Option<Original> {
    state::with(|s| s.vanish.as_ref().ok()?.original(uuid)).flatten()
}

/// Never record the kit's temporary flight grant as a permanent ability.
pub fn before_vanish(host: &dyn ServerHost, uuid: u128) -> Option<Original> {
    state::with(|s| s.before_kit.get(&uuid).copied())
        .flatten()
        .or_else(|| Original::capture(host, uuid))
}

/// Capture legacy entries before either temporary flight or spectator can be saved.
fn ensure_original(host: &dyn ServerHost, uuid: u128) -> Option<Original> {
    if let Some(original) = saved(uuid) {
        return Some(original);
    }
    let original = before_vanish(host, uuid)?;
    let name = state::name_of(host, uuid);
    actions::save_vanish(uuid, &name, Some(original)).then_some(original)
}

fn observe(host: &mut dyn ServerHost, uuid: u128) -> bool {
    let Some(player) = host.player(uuid) else {
        return false;
    };
    if ensure_original(host, uuid).is_none() {
        return false;
    }
    if player.game_mode(host) != Some(GameMode::Spectator) {
        actions::hold(host, uuid);
        player.set_game_mode(host, GameMode::Spectator);
    }
    if player.game_mode(host) != Some(GameMode::Spectator) {
        return false;
    }
    state::with(|s| {
        s.observers.insert(uuid);
        s.returning_on_join.remove(&uuid);
    });
    true
}

/// A successful /gamemode or F3+F4 selection replaces the return mode. Capture the
/// new mode's abilities before granting temporary flight for vanish or the staff kit.
pub fn manual_change(host: &mut dyn ServerHost, uuid: u128) {
    let Some(original) = Original::capture(host, uuid) else {
        return;
    };
    let Some((vanished, kit)) = state::with(|s| {
        let kit = s.in_mode.contains(&uuid);
        let vanished = s.vanished(uuid);
        if kit {
            s.before_kit.insert(uuid, original);
        }
        if vanished {
            s.reset_observer(uuid);
            if let Ok(vanish) = &mut s.vanish
                && let Err(error) = vanish.remember_mode(uuid, original)
            {
                eprintln!("[staff-tools] saving manual game mode: {error}");
            }
        }
        (vanished, kit)
    }) else {
        return;
    };
    if vanished {
        if let Some(player) = host.player(uuid) {
            maintain(host, player);
            show_hint(host, player);
        }
    } else if kit {
        modes::set_flight(host, uuid, true);
    }
}

pub fn maintain(host: &mut dyn ServerHost, player: PlayerRef) {
    let uuid = player.uuid();
    let Some(returning) = state::with(|s| {
        s.vanished(uuid)
            .then(|| s.returning_on_join.contains(&uuid))
    })
    .flatten() else {
        return;
    };
    let Some(mode) = player.game_mode(host) else {
        return;
    };
    let Some(original) = ensure_original(host, uuid) else {
        return;
    };
    if mode == GameMode::Spectator {
        state::with(|s| s.observers.insert(uuid));
        // Only an interrupted /vanish observe can need a safe return. A manual
        // change cancels this retry even if the destination is still loading.
        if returning && original.mode != GameMode::Spectator.id() {
            let (Some(level), Some(at)) = (player.level(host), player.entity().position(host))
            else {
                return;
            };
            if !level.is_loaded(host, at.map(|v| v.floor() as i32)) {
                return;
            }
            let _ = return_to_normal(host, uuid, original);
        }
        state::with(|s| s.returning_on_join.remove(&uuid));
    } else {
        state::with(|s| s.reset_observer(uuid));
        if player.abilities(host).is_some_and(|a| !a.may_fly) {
            modes::set_flight(host, uuid, true);
        }
    }
}

pub fn show_hint(host: &mut dyn ServerHost, player: PlayerRef) {
    let uuid = player.uuid();
    let key = state::with(|s| {
        if s.frozen(uuid) {
            Some("frozen-bar")
        } else if s.observing(uuid) {
            Some("observer-hint")
        } else if s.vanished(uuid) {
            Some("vanish-hint")
        } else {
            None
        }
    })
    .flatten();
    if let Some(key) = key {
        let _ = player.action_bar(host, state::message(key, &[]));
    }
}

fn clear(host: &dyn ServerHost, level: LevelRef, [x, y, z]: [f64; 3], flying: bool) -> bool {
    let body = [x - 0.3, y, z - 0.3, x + 0.3, y + 1.8, z + 0.3];
    if level.has_collisions(host, body) != Some(false) {
        return false;
    }
    // Missing chunks count as air to collision queries. Check the actual body cells too,
    // including the ones across a block boundary, to exclude fluids, fire and unloaded space.
    for bx in body[0].floor() as i32..=body[3].floor() as i32 {
        for bz in body[2].floor() as i32..=body[5].floor() as i32 {
            for by in body[1].floor() as i32..=body[4].floor() as i32 {
                let pos = [bx, by, bz];
                if !level.is_loaded(host, pos)
                    || level
                        .block_state(host, pos)
                        .and_then(|b| host.block_state_string(b))
                        .map(|name| crate::xray::is_air(crate::xray::block_id(&name)))
                        != Some(true)
                {
                    return false;
                }
            }
        }
    }
    if flying {
        return true;
    }
    let below = [
        x.floor() as i32,
        (y - 0.05).floor() as i32,
        z.floor() as i32,
    ];
    let Some(floor) = level.block_state(host, below) else {
        return false;
    };
    let Some(name) = host.block_state_string(floor) else {
        return false;
    };
    !matches!(
        crate::xray::block_id(&name),
        "minecraft:magma_block"
            | "minecraft:cactus"
            | "minecraft:campfire"
            | "minecraft:soul_campfire"
            | "minecraft:powder_snow"
    ) && level.has_collisions(host, [x - 0.1, y - 0.05, z - 0.1, x + 0.1, y, z + 0.1]) == Some(true)
}

/// Prefer the exact spot. Search close to the observer, with extra reach downward for flight.
fn landing([x, y, z]: [f64; 3], mut fits: impl FnMut([f64; 3]) -> bool) -> Option<[f64; 3]> {
    if fits([x, y, z]) {
        return Some([x, y, z]);
    }
    let center = [x.floor() + 0.5, y.floor(), z.floor() + 0.5];
    for r in 0i32..=4 {
        for dx in -r..=r {
            for dz in -r..=r {
                for dy in -r..=r {
                    if dx.abs() + dy.abs() + dz.abs() != r {
                        continue;
                    }
                    let at = [
                        center[0] + f64::from(dx),
                        center[1] + f64::from(dy),
                        center[2] + f64::from(dz),
                    ];
                    if fits(at) {
                        return Some(at);
                    }
                }
            }
        }
    }
    (5..=32)
        .map(|d| [center[0], center[1] - f64::from(d), center[2]])
        .find(|&at| fits(at))
}

fn return_to_normal(
    host: &mut dyn ServerHost,
    uuid: u128,
    mut original: Original,
) -> Result<(), &'static str> {
    if original.mode == GameMode::Spectator.id() {
        return Err("observer-spectator");
    }
    let player = host.player(uuid).ok_or("observer-failed")?;
    if player.game_mode(host) == Some(GameMode::Spectator) {
        // Check for a clear body, but keep the exact altitude when there is open air.
        original.flying = true;
        original.may_fly = true;
        restore_mode(host, player, original)?;
    }
    state::with(|s| s.reset_observer(uuid));
    Ok(())
}

pub fn restore(host: &mut dyn ServerHost, uuid: u128) -> Result<(), &'static str> {
    let player = host.player(uuid).ok_or("observer-failed")?;
    let Some(original) = saved(uuid) else {
        // A legacy entry whose first observe has yet to run has no mode to restore.
        return Ok(());
    };
    restore_mode(host, player, original)?;
    if state::with(|s| s.in_mode.contains(&uuid)) == Some(true) {
        modes::set_flight(host, uuid, true);
    }
    Ok(())
}

fn restore_mode(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    original: Original,
) -> Result<(), &'static str> {
    let mode = GameMode::from_id(original.mode).ok_or("observer-failed")?;
    let losing_flight = !original.flying && player.abilities(host).is_some_and(|a| a.flying);
    if mode != GameMode::Spectator
        && (player.game_mode(host) == Some(GameMode::Spectator) || losing_flight)
    {
        let level = player.level(host).ok_or("observer-unsafe")?;
        let at = player.entity().position(host).ok_or("observer-unsafe")?;
        let safe =
            landing(at, |pos| clear(host, level, pos, original.flying)).ok_or("observer-unsafe")?;
        if safe != at && !player.entity().teleport_to(host, safe, None) {
            return Err("observer-unsafe");
        }
    }
    if player.game_mode(host) != Some(mode) {
        host.close_menu(player.uuid());
        player.set_game_mode(host, mode);
    }
    if player.game_mode(host) != Some(mode) || !original.restore_flight(host, player) {
        return Err("observer-failed");
    }
    Ok(())
}

pub fn switch(host: &mut dyn ServerHost, actor: &Actor, interact: bool) {
    let Some(uuid) = actor.uuid else {
        return actor.answer(host, "needs-player", &[]);
    };
    if state::with(|s| s.vanished(uuid)) != Some(true) {
        return actor.answer(host, "observer-required", &[]);
    }
    if interact {
        let Some(original) = saved(uuid) else {
            return actor.answer(host, "observer-failed", &[]);
        };
        if let Err(key) = return_to_normal(host, uuid, original) {
            return actor.answer(host, key, &[]);
        }
    } else if !observe(host, uuid) {
        return actor.answer(host, "observer-failed", &[]);
    }
    if let Some(player) = host.player(uuid) {
        show_hint(host, player);
    }
    let _ = state::record(
        actor,
        if interact {
            "vanish-interact"
        } else {
            "vanish-observe"
        },
        None,
        "",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leave_a_wall_at_the_nearest_safe_position_or_stay_an_observer() {
        let wall = [-0.8, 63.8, 1.9];
        let safe = [-0.5, 64.0, 1.5];
        assert_eq!(landing(wall, |p| p == safe || p[1] == 60.0), Some(safe));
        assert_eq!(landing(wall, |_| false), None);
        assert_eq!(landing(wall, |_| true), Some(wall));
    }
}
