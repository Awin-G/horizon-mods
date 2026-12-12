use super::*;
// One parcel per cross-region staff move. No region holds a lock while waiting for another.
const NS: &str = "staff_tools_moves";

fn place((id, kind): (u128, Kind)) -> Place {
    Place::new(
        id,
        if kind == Kind::Ender {
            "ender"
        } else {
            "player"
        },
    )
}

fn kind(place: &Place) -> Kind {
    if place.kind == "ender" {
        Kind::Ender
    } else {
        Kind::Player
    }
}

fn journal<T>(f: impl FnOnce(&mut crate::owed::Owed) -> Result<T, String>) -> Result<T, String> {
    state::with(|s| f(&mut s.owed)).ok_or("staff-tools stopped")?
}

// A region cannot save between these synchronous calls. Install the receipt before
// touching the inventory and restore the old compound on a refused move.
fn marked(
    host: &mut dyn ServerHost,
    uuid: u128,
    id: &str,
    flag: u8,
    change: impl FnOnce(&mut dyn ServerHost) -> Result<(), String>,
) -> Result<(), String> {
    if !far::holds(host, uuid) || state::with(|s| s.in_mode.contains(&uuid)) != Some(false) {
        return Err("player unavailable".into());
    }
    let player = host.player(uuid).ok_or("player left")?;
    let data = player
        .persistent_data(host)
        .ok_or("cannot read player data")?;
    let listed = state::with(|s| s.owed.listed()).ok_or("staff-tools stopped")?;
    let data = txlog::without_stale(&data, NS, |key| listed.contains(key)).unwrap_or(data);
    let flags = txlog::flags_in(&data, NS, id);
    if flags & flag != 0 {
        return Ok(());
    }
    player
        .set_persistent_data(host, txlog::with_flag(&data, NS, id, flag))
        .map_err(|e| format!("{e:?}"))?;
    if let Err(e) = change(host) {
        player
            .set_persistent_data(host, data)
            .map_err(|e| format!("failed to undo receipt: {e:?}"))?;
        return Err(e);
    }
    Ok(())
}

pub(super) fn start_move(
    host: &mut dyn ServerHost,
    op: u128,
    from: (u128, Kind, usize),
    to: (u128, Kind),
    stack: ItemStack,
    ctx: Ctx,
) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let at = store::now_ms();
    let id = format!("{at:x}-{op:x}-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let Some(data) = modes::encode_stack(host, &stack)
        .filter(|s| modes::decode_stack(host, s).as_ref() == Some(&stack))
    else {
        return finish(host, op, &ctx, Err("cannot save this stack".into()));
    };
    let item = Item {
        slot: Some(from.2 as u32),
        data,
        item: stack.item().id(host),
        count: stack.count(),
    };
    let parcel = Parcel {
        id: id.clone(),
        from: Some(place((from.0, from.1))),
        to: place(to),
        items: vec![item],
        done: None,
        retaking: false,
        note: String::new(),
    };
    let tx = Tx {
        id: id.clone(),
        state: State::Planned,
        at,
        parcels: vec![parcel],
    };
    if let Err(e) = journal(|j| j.begin(tx)) {
        return finish(host, op, &ctx, Err(e));
    }
    let expired = id.clone();
    let cancel = ctx.clone();
    far::at_guarded(
        host,
        from.0,
        move |h| {
            abort_move(&expired, true);
            reply(h, op, cancel, Err("the player left".into()));
        },
        move |h| {
            if let Err(e) = marked(h, from.0, &id, OUT, |h| {
                take_stack_here(h, from.0, from.1, from.2, &stack)
            }) {
                abort_move(&id, true);
                return reply(h, op, ctx, Err(e));
            }
            let expired = id.clone();
            let cancel = ctx.clone();
            far::at_guarded(
                h,
                to.0,
                move |h| {
                    abort_move(&expired, false);
                    reply(h, op, cancel, Err("the player left".into()));
                },
                move |h| {
                    let result = journal(|j| j.pay(&id)).and_then(|()| {
                        let r =
                            marked(h, to.0, &id, IN, |h| give_whole_here(h, to.0, to.1, &stack));
                        if r.is_err()
                            && let Err(e) = journal(|j| j.retreat(&id))
                        {
                            eprintln!("[staff-tools] move {id} refund failed: {e}");
                        }
                        r
                    });
                    if result.is_err() {
                        abort_move(&id, false)
                    }
                    reply(h, op, ctx, result);
                },
            );
        },
    );
}

fn abort_move(id: &str, never_out: bool) {
    let absent = if never_out {
        vec![id.to_owned()]
    } else {
        vec![]
    };
    if let Err(e) = journal(|j| j.abort(id, &absent)) {
        eprintln!("[staff-tools] move {id}: {e}")
    }
}

fn saved(host: &dyn ServerHost, place: &Place, id: &str) -> Option<u8> {
    Some(txlog::flags_in_file(
        &host.offline_player_data(place.id()?)?,
        NS,
        id,
    ))
}

pub fn recover(host: &mut dyn ServerHost) {
    for tx in state::with(|s| s.owed.txs()).unwrap_or_default() {
        for p in tx.parcels.iter().filter(|p| p.done.is_none()) {
            let from = p
                .from
                .as_ref()
                .and_then(|f| saved(host, f, &p.id))
                .unwrap_or_default();
            let to = saved(host, &p.to, &p.id).unwrap_or_default();
            let plan = txlog::plan_startup(tx.state, p, from, to);
            let result = journal(|j| {
                if plan.take {
                    let source = p.from.as_ref().ok_or("missing source")?;
                    let uuid = source.id().ok_or("invalid source")?;
                    let item = p.items.first().ok_or("empty parcel")?;
                    let stack = modes::decode_stack(host, &item.data).ok_or("cannot read stack")?;
                    let slot = item.slot.ok_or("no source slot")? as usize;
                    let slots = host
                        .server_player_inventory(uuid, game_kind(kind(source)))
                        .map_err(|e| e.to_string())?
                        .slots;
                    if slots.get(slot).and_then(Option::as_ref) == Some(&stack) {
                        j.retaking(&tx.id, &p.id)?;
                        take_stack_here(host, uuid, kind(source), slot, &stack)?;
                    } else if !p.retaking || !matches!(slots.get(slot), Some(None)) {
                        return Err("saved slot changed before recovery".into());
                    }
                }
                if let Some(owner) = plan.keep_for {
                    j.owe(&tx.id, &p.id, owner)
                } else {
                    j.done(&tx.id, &p.id, plan.done.ok_or("no recovery decision")?)
                }
            });
            if let Err(e) = result {
                state::with(|s| {
                    s.owed
                        .note(&tx.id, &p.id, &format!("recovery blocked: {e}"))
                });
                eprintln!("[staff-tools] move {} recovery failed: {e}", tx.id)
            }
        }
    }
}

pub(super) fn deliver_owed(host: &mut dyn ServerHost) {
    if state::with(|s| s.owed.has_any()) != Some(true) {
        return;
    }
    let txs = state::with(|s| s.owed.txs()).unwrap_or_default();
    for tx in txs {
        for p in tx.parcels.clone().into_iter().filter(|p| p.done.is_none()) {
            if p.note.starts_with("recovery blocked:") {
                continue;
            }
            let owner = match tx.state {
                State::Planned => continue,
                State::Paid => &p.to,
                State::Aborted => match &p.from {
                    Some(f) => f,
                    None => continue,
                },
            };
            if saved(host, owner, &p.id).is_some_and(|f| f & IN != 0)
                && p.from
                    .as_ref()
                    .is_none_or(|s| saved(host, s, &p.id).is_some_and(|f| f & OUT != 0))
            {
                if let Err(e) = journal(|j| j.done(&tx.id, &p.id, "saved")) {
                    eprintln!("[staff-tools] {e}")
                }
                continue;
            }
            let Some(uuid) = owner.id() else { continue };
            let k = kind(owner);
            let tx = tx.clone();
            far::at(host, uuid, move |h| {
                let Some((current, live)) = state::with(|s| s.owed.parcel(&tx.id, &p.id)).flatten()
                else {
                    return;
                };
                if current != tx.state || live.done.is_some() {
                    return;
                }
                if let Some(item) = p.items.first()
                    && let Some(stack) = modes::decode_stack(h, &item.data)
                {
                    let _ = marked(h, uuid, &p.id, IN, |h| give_whole_here(h, uuid, k, &stack));
                }
            });
        }
    }
}
