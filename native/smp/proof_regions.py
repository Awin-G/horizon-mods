"""The SMP and staff-tools between players in different regions, on a real dedicated server.

    python3 proof_regions.py ENGINE CTL RESOURCES OUT [--regions on|off] [--crash|--crash-planned|--crash-staff|--crash-split]

ENGINE is a dedicated-server engine built with BOTH mods, because `/invsee` and `/endersee` are staff-tools' since the
SMP's 0.38.0 and the SMP no longer registers them: put copies of `native/smp` and `native/staff-tools` in one folder
and run `horizon-launcher native-build FOLDER --server-output DIR --trust-native-code`; ENGINE is `DIR/horizon-engine`
(see the README, "Prove it across regions"). CTL is a `horizon-ctl` with a `horizon-client` beside it (the stock game:
players install nothing for these mods); RESOURCES is the prepared game files. The server and both clients run in fresh
temporary folders and no audio. `--regions on` (the default) runs the server with `HORIZON_REGIONS=1`, as
`[regions] enabled = true` does, and puts Steve 4,800 blocks from Alex so that each has a region of its own; `off` runs
the same steps with one game (nothing about the mods' answers may change).

Alex (an operator) and Steve play. Every step is checked from the clients' own screens, chat and COMPLETE inventories
(each client's whole `inventory` counts, not the items a step is about) and from the files the server wrote:
the SMP's `world/horizon-smp/audit.log` and `economy.json`, staff-tools' `horizon-mod-data/staff_tools/staff.log`.

1. Money. Alex gives each player coins (`/eco give`), pays Steve across the regions (`/pay`: both lines, both
   balances) and a payment beyond Alex's balance is refused with nothing moved.
2. Live menus of the SMP for Steve, the player the other region holds: `/market` opens and is closed in his region
   when Alex turns the market off (and `/worth` is then refused); `/shop` buys an item and sells it back, each
   price in his chat the exact change of his balance and in the audit; `/sell` takes a stack out of his inventory
   into the menu, closes with the market switched off and gives it back (or sells it: never both, never neither);
   `/sell` again sells it when the menu closes; `/ah` opens and is closed when the auction is switched off.
3. `/rtp` (and the refusal in the Nether, its cooldown, the chunk it holds let go: `proof.rtp`) for Steve; he is put
   back far from Alex afterwards.
4. `/invsee Steve` opens Steve's inventory as live ("online"), not as his saved file; the menu shows exactly what he
   holds. A click on one of his stacks takes it whole into Alex's inventory, and Steve's own client loses it; a click
   on one of Alex's puts it into his. A move refused for want of room ("Nothing moved: no room.") leaves BOTH
   complete inventories as they were. `/endersee Steve` the same for the ender chest.
5. The staff's records in `staff.log`, as the files hold them: who (Alex's UUID and name), whom (Steve's), what. Each
   move is written (`invsee-take` / `invsee-put`, "N item") before it is made, so a refused move is there too; a menu
   closed with moves has its one `invsee-summary`; nothing is `invsee-lost` or left owed in `owed.json`.
6. A trade between them: a full inventory refuses with nothing moved, the trade stays open with both confirmations
   cleared (`trade`, `trade_failed` in `audit.log`); then both offers swap, with the money (`trade`, `trade_money`
   with each side's balance before); nothing is `trade_lost`.
7. Steve leaves; `/invsee Steve` reads his saved file ("offline"), the menu shows his whole saved inventory, takes
   from it, and a second look finds it empty (nothing copied).
8. Afterwards every balance in `economy.json` is what the steps made it and `/balance` said.

What the proof does not cover: `proof.py`'s own `/invsee`, `/vanish`, `/report` and `/smpadmin lastpos` steps still
predate the split and need staff-tools in the engine to be reconciled; this script does not run them.
"""

import hashlib
import importlib.util
import json
import os
import re
import shutil
import sys
import tempfile
import time
import uuid
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("smp_proof", HERE / "proof.py")
proof = importlib.util.module_from_spec(spec)
spec.loader.exec_module(proof)
Client, Server, free_port = proof.Client, proof.Server, proof.free_port

FAR = 4800
PANE = "_stained_glass_pane"


# ---- files the server wrote ----------------------------------------------------------------------------------------

def audit_lines(data):
    path = data / "audit.log"
    return [json.loads(line) for line in path.read_text().splitlines() if line.strip()] if path.exists() else []


def staff_log_path(server):
    """staff-tools' `staff.log`: in `horizon-mod-data/staff_tools/` of the game folder (the server's)."""
    wanted = server.folder / "horizon-mod-data" / "staff_tools" / "staff.log"
    if wanted.exists():
        return wanted
    found = [p for p in server.folder.rglob("staff.log") if p.parent.name == "staff_tools"]
    assert len(found) == 1, f"staff-tools' staff.log: expected one, found {found} (is staff-tools in the engine?)"
    return found[0]


def staff_rows(server):
    return [json.loads(line) for line in staff_log_path(server).read_text().splitlines() if line.strip()]


# ---- waiting and reading the clients ----------------------------------------------------------------------------------

def wait_until(what, test, seconds=30, interval=0.5):
    end = time.time() + seconds
    while time.time() < end:
        if test():
            return
        time.sleep(interval)
    raise AssertionError(f"timed out waiting for {what}")


def tell(client, line):
    """A command typed in chat, not waiting for an answer (a menu opening says nothing)."""
    client.run("chat", line)


def holds(c):
    """Everything the client's inventory holds, item (without `minecraft:`) to count."""
    counts = c.run("inventory").get("counts", {})
    return {k.removeprefix("minecraft:"): v for k, v in counts.items() if v}


def expect(c, expected, what, seconds=20):
    """The client's WHOLE inventory is exactly `expected` (it may take a moment to arrive)."""
    got = {}

    def same():
        nonlocal got
        got = holds(c)
        return got == expected
    try:
        wait_until(f"{c.name} to hold {expected} ({what})", same, seconds)
    except AssertionError:
        raise AssertionError(f"{what}: {c.name} holds {got}, expected {expected}") from None


def shown(menu, limit=45):
    """What a menu shows of the other's inventory or ender chest: item to count, panes (fillers, labels) left out."""
    out = {}
    for slot, e in menu.items():
        if slot < limit and not e["item"].endswith(PANE):
            name = e["item"].removeprefix("minecraft:")
            out[name] = out.get(name, 0) + e["count"]
    return out


def expect_menu(c, expected, what, seconds=20):
    got = {}

    def same():
        nonlocal got
        got = shown(c.menu())
        return got == expected
    try:
        wait_until(f"the menu of {c.name} to show {expected} ({what})", same, seconds)
    except AssertionError:
        raise AssertionError(f"{what}: {c.name}'s menu shows {got}, expected {expected}") from None


def menu_of(client, what, seconds=20):
    wait_until(what, lambda: client.menu().get(49), seconds)
    return client.menu()


def said(client, text):
    """How many chat lines of the client hold `text`."""
    return sum(text in line for line in client.chat())


def wait_said(client, text, before, what, seconds=20):
    wait_until(what, lambda: said(client, text) > before, seconds)


def balance(c):
    lines = c.say("/balance")
    for line in lines:
        m = re.search(r"Balance: ([\d,]+) coins?", line)
        if m:
            return int(m.group(1).replace(",", ""))
    raise AssertionError(f"{c.name}: no balance in {lines}")


def fill(server, c, stacks_used, item="minecraft:dirt"):
    """Fills the rest of `c`'s 36 slots exactly (the client holds `stacks_used` stacks already): no drops."""
    server.console(f"give {c.name} {item} {64 * (36 - stacks_used)}")


def separate(server, steve, regions):
    """Steve far from Alex: a region each with regions on, the same steps either way."""
    if regions:
        server.console(f"tp Steve {FAR} -60 {FAR}")
        wait_until("Steve reaches the far region", lambda: proof.near(proof.where(steve)[1], [FAR, -60, FAR]))
        time.sleep(10)
        before = len(server.lines)
        server.console("tps")
        time.sleep(2)
        samples = server.lines[before:]
        print("tps:", *samples[-12:], sep="\n  ")
        assert any("Regions: 2 " in line for line in samples), samples
        assert sum("minecraft:overworld near " in line and "1 players" in line for line in samples) == 2, samples


def restore_far(server, regions):
    if regions:
        server.console(f"execute in minecraft:overworld run tp Steve {FAR} -60 {FAR}")
        time.sleep(8)


# ---- money --------------------------------------------------------------------------------------------------------------

def money(server, alex, steve, bal):
    """/eco give, /pay across regions, a payment refused."""
    r = {}
    r["give_alex"] = alex.say("/eco give Alex 1000 proof: regions funds")
    assert any("gave 1,000 coins to Alex" in l for l in r["give_alex"]), r
    r["give_steve"] = alex.say("/eco give Steve 500 proof: regions funds")
    assert any("gave 500 coins to Steve" in l for l in r["give_steve"]), r
    bal.update(Alex=1000, Steve=500)
    assert (balance(alex), balance(steve)) == (1000, 500)
    r["pay"] = alex.say("/pay Steve 50")
    assert any("You paid 50 coins to Steve" in l for l in r["pay"]), r
    wait_until("Steve's line", lambda: said(steve, "Alex paid you 50 coins") == 1, 20)
    bal.update(Alex=950, Steve=550)
    assert (balance(alex), balance(steve)) == (950, 550)
    r["too_much"] = alex.say("/pay Steve 5000")
    assert any("You only have" in l for l in r["too_much"]), r
    assert (balance(alex), balance(steve)) == (950, 550), "a refused payment moves nothing"
    return r


# ---- the SMP's live menus for the player the other region holds -------------------------------------------------------

def switch(alex, part, on):
    if on:
        lines = alex.say("/smp on")
        assert any("Turned on again:" in l for l in lines), lines
    else:
        lines = alex.say(f"/smp off {part} proof")
        assert any(f"Turned off: {part} (proof)" in l for l in lines), lines


def spent(lines, what):
    """The coins in a shop line ("Bought 1 iron ingot at 15 coins each: 15 coins.")."""
    for line in lines:
        m = re.search(rf"{what} .* coins each: ([\d,]+) coins", line)
        if m:
            return int(m.group(1).replace(",", ""))
    raise AssertionError(f"no {what!r} line in {lines}")


def sale(data, kind, count, item):
    """The coins of the last audit line of a sale/purchase `kind count item`."""
    rows = [a for a in audit_lines(data) if a["kind"] == f"{kind} {count} {item}"]
    assert rows, (kind, count, item, [a["kind"] for a in audit_lines(data)][-12:])
    return abs(rows[-1]["amount"])


def menus(server, alex, steve, data, bal):
    r = {}
    server.console("clear Steve")
    time.sleep(2)
    expect(steve, {}, "Steve starts empty")
    # /market: opens for him, and is closed in his region when Alex turns the market off.
    tell(steve, "/market")
    wait_until("Steve's /market menu", lambda: steve.menu(), 20)
    r["market_title"] = "".join(s["text"] for s in steve.screen().get("title", []))
    switch(alex, "market", False)
    wait_until("Steve's market menu closed", lambda: not steve.menu(), 20)
    r["worth_off"] = steve.say("/worth diamond")
    assert any("The market is turned off for now" in l for l in r["worth_off"]), r
    switch(alex, None, True)
    # /shop: one iron ingot bought and sold back, each price in his chat the change of his balance.
    tell(steve, "/shop")
    wait_until("Steve's /shop menu", lambda: steve.menu().get(10), 20)
    menu = steve.menu()
    assert menu[10]["item"] == "minecraft:wheat" and menu[48]["item"] == "minecraft:gold_ingot", menu
    steve.click(300 + 11)  # Mining
    menu = steve.menu()
    assert [menu[i]["item"] for i in range(3)] == ["minecraft:coal", "minecraft:copper_ingot",
                                                   "minecraft:iron_ingot"], menu
    steve.click(300 + 2)  # one iron ingot
    expect(steve, {"iron_ingot": 1}, "one iron ingot bought")
    r["bought"] = steve.chat()[-4:]
    cost = spent(r["bought"], "Bought 1 iron ingot")
    assert cost == sale(data, "buy", 1, "minecraft:iron_ingot"), (cost, r)
    assert balance(steve) == bal["Steve"] - cost, (balance(steve), bal, cost)
    steve.click(steve.slot_of("minecraft:iron_ingot"))
    expect(steve, {}, "the iron ingot sold back")
    r["sold"] = steve.chat()[-4:]
    got = spent(r["sold"], "Sold 1 iron ingot")
    assert got == sale(data, "sell", 1, "minecraft:iron_ingot"), (got, r)
    bal["Steve"] += got - cost
    assert balance(steve) == bal["Steve"], (balance(steve), bal)
    steve.run("close")
    time.sleep(1)
    assert not steve.menu()
    # /sell: a stack goes into the menu (out of his inventory); the market turned off closes it from Alex's
    # region and the stack is his again (or paid: never both, never neither).
    server.console("give Steve minecraft:diamond 4")
    time.sleep(2)
    expect(steve, {"diamond": 4}, "four diamonds given")
    tell(steve, "/sell")
    time.sleep(3)
    r["sell_title"] = "".join(s["text"] for s in steve.screen().get("title", []))
    assert r["sell_title"], "the /sell menu is open"
    steve.click(steve.slot_of("minecraft:diamond"))
    wait_until("the diamonds in the /sell menu", lambda: shown(steve.menu(), 54) == {"diamond": 4}, 20)
    expect(steve, {}, "the stack is in the menu, not in the inventory")
    kept_before = len([a for a in audit_lines(data) if a["kind"].startswith("sell 4 ")])
    switch(alex, "market", False)
    wait_until("Steve's /sell menu closed", lambda: not steve.menu(), 20)
    time.sleep(2)
    left = holds(steve).get("diamond", 0)
    paid = len([a for a in audit_lines(data) if a["kind"].startswith("sell 4 ")]) - kept_before
    assert (left, paid) in ((4, 0), (0, 1)), ("a /sell closed by the switch: neither lost nor doubled", left, paid)
    assert set(holds(steve)) <= {"diamond"}, holds(steve)
    r["switched_off_sell"] = {"kept": left, "paid": paid}
    if paid:
        bal["Steve"] += sale(data, "sell", 4, "minecraft:diamond")
    switch(alex, None, True)
    assert balance(steve) == bal["Steve"], (balance(steve), bal)
    # /sell again with the market on: sold when the menu closes, the coins as the audit holds them.
    server.console("clear Steve")
    server.console("give Steve minecraft:diamond 4")
    time.sleep(2)
    expect(steve, {"diamond": 4}, "four diamonds again")
    tell(steve, "/sell")
    time.sleep(3)
    steve.click(steve.slot_of("minecraft:diamond"))
    wait_until("the diamonds in the /sell menu", lambda: shown(steve.menu(), 54) == {"diamond": 4}, 20)
    steve.run("close")
    expect(steve, {}, "the diamonds sold")
    wait_until("server confirms the diamond sale", lambda: sum(a["kind"] == "sell 4 minecraft:diamond" for a in audit_lines(data)) > kept_before + paid, 20)
    coins = sale(data, "sell", 4, "minecraft:diamond")
    assert coins > 0
    bal["Steve"] += coins
    assert balance(steve) == bal["Steve"], (balance(steve), bal, coins)
    r["sell_coins"] = coins
    # /ah: opens, and is closed in his region when the auction is switched off.
    tell(steve, "/ah")
    wait_until("Steve's /ah menu", lambda: steve.menu(), 20)
    switch(alex, "auction", False)
    wait_until("Steve's /ah menu closed", lambda: not steve.menu(), 20)
    switch(alex, None, True)
    server.console("clear Steve")
    time.sleep(1)
    expect(steve, {}, "Steve ends empty")
    return r


# ---- /rtp ----------------------------------------------------------------------------------------------------------------

def rtp(server, alex, steve, data, regions):
    """`/rtp` for Steve (proof.rtp: refused in the Nether, 500..10,000 blocks from the spawn on solid ground,
    cooldown, the held chunk let go); the spawn is Alex's. He is put back far from her."""
    assert any("The spawn is here now." in l for l in alex.say("/setspawn"))
    server.console("save-all")
    places = data / "places.json"
    wait_until("places.json with the spawn", lambda: places.exists() and "spawn" in json.loads(places.read_text()), 30)
    r = proof.rtp(server, steve, data)
    restore_far(server, regions)
    return {k: r[k] for k in ("nether", "landed", "at", "distance", "ground", "again")}


# ---- /invsee and /endersee ---------------------------------------------------------------------------------------------

def invsee_online(server, alex, steve):
    """Alex takes Steve's torches and puts three diamonds into his inventory, each a move across regions; a full
    inventory on either side refuses with nothing lost or copied; every inventory is checked whole."""
    r = {}
    server.console("clear Alex")
    server.console("clear Steve")
    server.console("give Steve minecraft:torch 7")
    server.console("give Alex minecraft:diamond 3")
    expect(alex, {"diamond": 3}, "Alex's start")
    expect(steve, {"torch": 7}, "Steve's start")
    tell(alex, "/invsee Steve")
    menu = menu_of(alex, "Steve's inventory menu")
    r["info"] = menu[49]
    # Live, not Steve's saved file: his region holds him, not Alex's.
    assert menu[49]["item"] == "minecraft:player_head", menu[49]
    assert "online" in json.dumps(menu[49]) and "offline" not in json.dumps(menu[49]), menu[49]
    assert shown(menu) == {"torch": 7}, menu
    torch = next(slot for slot, e in menu.items() if e["item"] == "minecraft:torch" and slot < 36)
    # Take: Steve's seven torches into Alex's inventory.
    alex.click(300 + torch)
    expect(alex, {"diamond": 3, "torch": 7}, "the torches taken")
    expect(steve, {}, "the torches gone from Steve")
    expect_menu(alex, {}, "the menu follows")
    # Put: three of Alex's diamonds into Steve's inventory.
    alex.click(alex.slot_of("minecraft:diamond"))
    expect(steve, {"diamond": 3}, "the diamonds given")
    expect(alex, {"torch": 7}, "the diamonds gone from Alex")
    expect_menu(alex, {"diamond": 3}, "the menu follows")
    # A full inventory of Alex's refuses a take: the stack stays Steve's, nothing moves either way.
    server.console("give Steve minecraft:emerald 5")
    fill(server, alex, 1)  # one stack of torches
    expect(steve, {"diamond": 3, "emerald": 5}, "Steve's emeralds")
    expect(alex, {"torch": 7, "dirt": 2240}, "Alex's inventory is full")
    expect_menu(alex, {"diamond": 3, "emerald": 5}, "the menu shows the emeralds")
    refused = said(alex, "Nothing moved: no room.")
    emerald = next(slot for slot, e in alex.menu().items() if e["item"] == "minecraft:emerald" and slot < 36)
    alex.click(300 + emerald)
    wait_said(alex, "Nothing moved: no room.", refused, "the refusal of the take")
    time.sleep(3)
    expect(steve, {"diamond": 3, "emerald": 5}, "the refused take left Steve's inventory whole")
    expect(alex, {"torch": 7, "dirt": 2240}, "the refused take left Alex's inventory whole")
    r["full_alex"] = alex.chat()[-3:]
    # A full inventory of Steve's refuses a put: the stack stays Alex's.
    server.console("clear Alex")
    server.console("give Alex minecraft:gold_ingot 4")
    fill(server, steve, 2)  # a stack of diamonds and one of emeralds
    expect(alex, {"gold_ingot": 4}, "Alex's gold")
    expect(steve, {"diamond": 3, "emerald": 5, "dirt": 2176}, "Steve's inventory is full")
    refused = said(alex, "Nothing moved: no room.")
    alex.click(alex.slot_of("minecraft:gold_ingot"))
    wait_said(alex, "Nothing moved: no room.", refused, "the refusal of the put")
    time.sleep(3)
    expect(alex, {"gold_ingot": 4}, "the refused put left Alex's inventory whole")
    expect(steve, {"diamond": 3, "emerald": 5, "dirt": 2176}, "the refused put left Steve's inventory whole")
    r["full_steve"] = alex.chat()[-3:]
    server.console("clear Steve minecraft:dirt")
    expect(steve, {"diamond": 3, "emerald": 5}, "Steve's dirt cleared")
    alex.click(300 + 53)  # close: the summary is written
    time.sleep(2)
    assert not alex.menu()
    return r


def endersee_online(server, alex, steve):
    """The ender chest of a player in another region: Alex takes 9 emeralds, puts 2 gold ingots."""
    r = {}
    server.console("clear Alex")
    server.console("give Alex minecraft:gold_ingot 2")
    server.console("item replace entity Steve enderchest.0 with minecraft:emerald 9")
    expect(alex, {"gold_ingot": 2}, "Alex's start")
    time.sleep(2)
    steve_before = holds(steve)
    tell(alex, "/endersee Steve")
    menu = menu_of(alex, "Steve's ender chest menu")
    assert "online" in json.dumps(menu[49]) and "offline" not in json.dumps(menu[49]), menu[49]
    assert shown(menu, 27) == {"emerald": 9}, menu
    assert menu[0]["item"] == "minecraft:emerald" and menu[0]["count"] == 9, menu
    alex.click(300)
    expect(alex, {"gold_ingot": 2, "emerald": 9}, "the emeralds taken")
    expect_menu(alex, {}, "the ender chest is empty")
    alex.click(alex.slot_of("minecraft:gold_ingot"))
    expect(alex, {"emerald": 9}, "the gold put away")
    expect_menu(alex, {"gold_ingot": 2}, "the chest holds the gold")
    r["ender"] = {i: e for i, e in alex.menu().items() if i < 27}
    assert holds(steve) == steve_before, "the ender chest moves leave his inventory alone"
    alex.click(300 + 53)
    time.sleep(2)
    assert not alex.menu()
    return r


# ---- /trade ---------------------------------------------------------------------------------------------------------------

def trades_across(server, alex, steve, bal):
    """A trade between the two: a full inventory refuses with nothing moved and the trade stays; then Alex's
    diamonds for Steve's emeralds and 35 coins."""
    r = {}
    server.console("clear Alex")
    server.console("clear Steve")
    server.console("give Alex minecraft:diamond 10")
    server.console("give Steve minecraft:emerald 5")
    expect(alex, {"diamond": 10}, "Alex's diamonds")
    expect(steve, {"emerald": 5}, "Steve's emeralds")
    # Steve's inventory is full (his emeralds and 35 stacks of dirt) and he offers nothing: the diamonds have no room.
    fill(server, steve, 1)
    expect(steve, {"emerald": 5, "dirt": 2240}, "Steve is full")
    assert (balance(alex), balance(steve)) == (bal["Alex"], bal["Steve"])
    proof.open_trade(alex, steve)
    alex.click(alex.slot_of("minecraft:diamond"))
    alex.click(proof.CONFIRM)
    steve.click(proof.CONFIRM)
    wait_until("the refusal", lambda: any("The trade didn't go through" in l and "no room" in l
                                          for l in alex.chat()[-6:]), 30)
    time.sleep(3)
    r["full"] = alex.chat()[-4:]
    expect(alex, {"diamond": 10}, "the refused trade left Alex's inventory whole")
    expect(steve, {"emerald": 5, "dirt": 2240}, "the refused trade left Steve's inventory whole")
    assert (balance(alex), balance(steve)) == (bal["Alex"], bal["Steve"]), "no coins moved"
    assert alex.menu().get(45, {}).get("item") == "minecraft:lime_stained_glass_pane", "confirmations cleared"
    assert alex.menu() and steve.menu(), "the trade stays open"
    assert steve.menu().get(proof.THEIR_FIRST, {}).get("item") == "minecraft:diamond", "refund removed Alex's offer"
    server.console("clear Steve minecraft:dirt")
    expect(steve, {"emerald": 5}, "Steve's dirt cleared")
    steve.click(steve.slot_of("minecraft:emerald"))
    steve.say("/trade money 35")
    alex.click(proof.CONFIRM)
    steve.click(proof.CONFIRM)
    wait_until("the swap", lambda: alex.count("minecraft:emerald") == 5, 30)
    wait_until("the done line", lambda: any("Trade with Steve done" in l for l in alex.chat()[-6:]), 20)
    r["done"] = alex.chat()[-3:]
    expect(alex, {"emerald": 5}, "Alex ends with Steve's emeralds only")
    expect(steve, {"diamond": 10}, "Steve ends with Alex's diamonds only")
    assert not alex.menu() and not steve.menu(), "both menus closed"
    bal["Alex"] += 35
    bal["Steve"] -= 35
    assert (balance(alex), balance(steve)) == (bal["Alex"], bal["Steve"]), (bal, "35 coins from Steve to Alex")
    return r


# ---- Steve leaves ----------------------------------------------------------------------------------------------------------

def offline(server, alex, steve):
    """Steve leaves: /invsee reads his saved file ("offline"), shows all of it, takes from it, and a second look
    finds nothing left."""
    steve.quit()
    time.sleep(4)
    server.console("save-all")
    time.sleep(3)
    tell(alex, "/invsee Steve")
    menu = menu_of(alex, "Steve's saved inventory")
    assert "offline" in json.dumps(menu[49]), menu[49]
    assert shown(menu) == {"diamond": 10}, menu
    diamond = next(slot for slot, e in menu.items() if e["item"] == "minecraft:diamond" and slot < 36)
    alex.click(300 + diamond)
    expect(alex, {"emerald": 5, "diamond": 10}, "the diamonds taken from the file")
    expect_menu(alex, {}, "the saved inventory is empty after the take")
    alex.click(300 + 53)
    time.sleep(2)
    # Again: his file holds nothing, so nothing was copied.
    tell(alex, "/invsee Steve")
    menu = menu_of(alex, "Steve's saved inventory again")
    assert "offline" in json.dumps(menu[49]) and shown(menu) == {}, menu
    alex.click(300 + 53)
    time.sleep(1)
    return {"took_offline": 10}


# ---- the files ------------------------------------------------------------------------------------------------------------

def check_staff_log(server, uuids):
    """staff-tools' staff.log: who, whom, what, in order; refused moves are there (asked before made); no loss."""
    rows = [r for r in staff_rows(server) if r["action"].startswith(("invsee", "endersee"))]
    got = [(r["action"], r["detail"]) for r in rows]
    expected = [
        ("invsee", "opened"),
        ("invsee-take", "7 minecraft:torch"),
        ("invsee-put", "3 minecraft:diamond"),
        ("invsee-take", "5 minecraft:emerald"),     # asked, then refused: no room
        ("invsee-put", "4 minecraft:gold_ingot"),   # asked, then refused: no room
        ("invsee-summary", "took 7 torch; put 3 diamond"),
        ("endersee", "opened"),
        ("invsee-take", "9 minecraft:emerald"),
        ("invsee-put", "2 minecraft:gold_ingot"),
        ("invsee-summary", "took 9 emerald; put 2 gold_ingot"),
        ("invsee", "opened"),                       # Steve offline
        ("invsee-take", "10 minecraft:diamond"),
        ("invsee-summary", "took 10 diamond"),
        ("invsee", "opened"),                       # and again: nothing left
    ]
    assert got == expected, (got, expected)
    for r in rows:
        assert (r["by"], r["by_name"], r["target"], r["target_name"]) == (
            uuids["Alex"], "Alex", uuids["Steve"], "Steve"), r
        assert r["time"] > 0
    assert [r["time"] for r in rows] == sorted(r["time"] for r in rows), "in the order they were made"
    assert not [r for r in staff_rows(server) if r["action"] == "invsee-lost"], "no stack was lost"
    # A stack that could not go back is kept in owed.json for its owner (when this staff-tools has one): none is.
    owed = staff_log_path(server).with_name("owed.json")
    if owed.exists():
        assert not json.loads(owed.read_text() or "{}").get("owed"), ("a stack is still owed", owed.read_text())
    return got


def check_audit(data, bal, uuids):
    """The SMP's audit.log and economy.json: the money steps, the trades, no loss."""
    audit = audit_lines(data)
    kinds = [a["kind"] for a in audit]
    assert not [k for k in kinds if k.endswith("_lost")], ("a stack nothing could take back", kinds)
    assert not [a for a in audit if a["kind"].startswith("invsee")], "invsee/endersee are staff-tools': none here"
    gives = [a for a in audit if a["kind"] == "eco_give"]
    assert [(a["to"], a["amount"]) for a in gives] == [(uuids["Alex"], 1000), (uuids["Steve"], 500)], gives
    pay = [a for a in audit if a["kind"] == "pay"]
    assert [(a["from"], a["to"], a["amount"]) for a in pay] == [(uuids["Alex"], uuids["Steve"], 50)], pay
    trade = [a for a in audit if a["kind"].startswith("trade")]
    assert [a["kind"] for a in trade] == ["trade", "trade_failed", "trade", "trade_money"], trade
    first, _, swap, moved = trade
    assert (first["a_items"][0]["item"], first["a_items"][0]["count"], first["b_items"]) == (
        "minecraft:diamond", 10, []), first
    assert (swap["a"], swap["b"], swap["a_money"], swap["b_money"]) == (uuids["Alex"], uuids["Steve"], 0, 35), swap
    assert [(i["item"], i["count"]) for i in swap["a_items"]] == [("minecraft:diamond", 10)], swap
    assert [(i["item"], i["count"]) for i in swap["b_items"]] == [("minecraft:emerald", 5)], swap
    assert (moved["from"], moved["to"], moved["amount"]) == (uuids["Steve"], uuids["Alex"], 35), moved
    assert (moved["from_before"], moved["to_before"]) == (bal["Steve"] + 35, bal["Alex"] - 35), (moved, bal)
    economy = json.loads((data / "economy.json").read_text())
    final = {a["name"]: a["balance"] for a in economy["accounts"].values()}
    assert final == {"Alex": bal["Alex"], "Steve": bal["Steve"]}, (final, bal)
    return {"balances": final, "audit": kinds}


def offline_uuid(name):
    return str(uuid.UUID(bytes=hashlib.md5(f"OfflinePlayer:{name}".encode()).digest(), version=3))


def crash_restart(server, alex, steve, out, mode):
    """Kill the server before payment or after delivery, then recover twice."""
    server.console("give Alex minecraft:diamond 10")
    server.console("give Steve minecraft:emerald 5")
    server.console("give Steve minecraft:torch 7")
    expect(alex, {"diamond": 10}, "Alex before the checkpoint")
    expect(steve, {"emerald": 5, "torch": 7}, "Steve before the checkpoint")
    start = len(server.lines)
    server.console("save-all flush")
    wait_until("checkpoint", lambda: any("Saved the game" in line for line in server.lines[start:]))
    files = [server.folder / "world" / "players" / "data" / f"{offline_uuid(name)}.dat"
             for name in ("Alex", "Steve")]
    assert len(files) == 2 and all(f.is_file() for f in files), files
    checkpoint = [f.read_bytes() for f in files]
    proof.open_trade(alex, steve)
    alex.click(alex.slot_of("minecraft:diamond"))
    steve.click(steve.slot_of("minecraft:emerald"))
    steve.say("/trade money 35")
    alex.click(proof.CONFIRM)
    clients = (alex, steve)
    if mode == "--crash-planned":
        # click() normally waits a second, longer than the entire settlement.
        economy = server.folder / "world" / "horizon-smp" / "economy.json"

        def transactions():
            return json.loads(economy.read_text()).get("ext", {}).get("trades", {}).get("txs", [])

        steve.run("click-slot", proof.CONFIRM)
        wait_until("trade journal", transactions, seconds=5, interval=0.002)
        expected = ({"diamond": 10}, {"emerald": 5, "torch": 7})
        balances = (950, 550)
    else:
        balances = (985, 515)
        steve.click(proof.CONFIRM)
        expect(alex, {"emerald": 5}, "trade received by Alex")
        expect(steve, {"diamond": 10, "torch": 7}, "trade received by Steve")
        tell(alex, "/invsee Steve")
        menu = menu_of(alex, "Steve's inventory")
        torch = next(i for i, e in menu.items() if i < 36 and e["item"] == "minecraft:torch")
        if mode == "--crash-staff":
            owed = staff_log_path(server).with_name("owed.json")

            def staff_transactions():
                if not owed.exists():
                    return []
                return json.loads(owed.read_text())["journal"]["txs"]

            alex.run("click-slot", 300 + torch)
            wait_until("staff move journal", staff_transactions, seconds=5, interval=0.002)
            expected = ({"emerald": 5}, {"diamond": 10, "torch": 7})
        else:
            alex.click(300 + torch)
            expected = ({"emerald": 5, "torch": 7}, {"diamond": 10})
            for c, items in zip(clients, expected):
                expect(c, items, "staff transfer complete")
    if mode == "--crash-split":
        steve.quit()
        wait_until("Steve's logout save", lambda: files[1].read_bytes() != checkpoint[1])
        checkpoint[1] = files[1].read_bytes()
    server.process.kill()
    server.process.wait(30)
    assert server.process.returncode < 0
    if mode == "--crash-planned":
        assert [t["state"] for t in transactions()] == ["planned"], "missed the pre-payment window"
    if mode == "--crash-staff":
        assert [t["state"] for t in staff_transactions()] == ["planned"], "missed the pending staff move"
    assert [f.read_bytes() for f in files] == checkpoint, "autosave intervened before the crash"
    for attempt in (1, 2):
        (out / f"before-restart-{attempt}.log").write_text("\n".join(server.lines))
        for c in clients:
            c.quit()
        server.start()
        recovered = [f.read_bytes() for f in files]
        for c in clients:
            c.join(server.port)
        for c, items in zip(clients, expected):
            expect(c, items, f"{c.name} after restart {attempt}")
        assert (balance(alex), balance(steve)) == balances, "wrong settlement after recovery"
        if attempt == 1:
            # No graceful save between recoveries. Only a durable receipt may
            # retire a delivery, even when the first recovery looked successful.
            server.process.kill()
            server.process.wait(30)
            assert server.process.returncode < 0
            assert [f.read_bytes() for f in files] == recovered, "autosave intervened during recovery"
            continue
        for c in clients:
            c.say("/ah claim")
            c.say("/ah claim")
        for c, items in zip(clients, expected):
            expect(c, items, "repeated claim must not duplicate")
            c.quit()
        server.stop()
        assert server.process.returncode == 0
    print(json.dumps({"proof": "crash-restart", "mode": mode, "restarts": 2, "ok": True}))


def run(engine, ctl, resources, out, regions=True, crash=False):
    out = Path(out)
    out.mkdir(parents=True, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="smp-regions-", dir=os.environ.get("TMPDIR")))
    port = free_port()
    flat = {"biome": "minecraft:plains", "layers": [
        {"block": "minecraft:bedrock", "height": 1}, {"block": "minecraft:dirt", "height": 2},
        {"block": "minecraft:grass_block", "height": 1}]}
    server = Server(Path(engine), resources, root / "server", port, {
        "max-players": "4", "server-ip": "127.0.0.1", "generator-settings": json.dumps(flat)})
    if regions:
        server.env["HORIZON_REGIONS"] = "1"
        server.env["HORIZON_PARALLEL_TICK"] = "1"
    alex = Client(ctl, resources, "Alex", root)
    steve = Client(ctl, resources, "Steve", root)
    results = {}
    bal = {}
    try:
        data = server.folder / "world" / "horizon-smp"
        data.mkdir(parents=True)
        (data / "config.json").write_text(json.dumps({"presence": {"daily_reward": 0, "reward_after_minutes": 0},
                                                      "starting_balance": 0,
                                                      "places": {"warmup_seconds": 2, "cooldown_seconds": 0, "rtp_cooldown_seconds": 300},
                                                      "market": {"dynamic": {"enabled": False}},
                                                      "casino": {"float": 0}}))
        # Returning players keep their spawn. A first join would spend the /rtp cooldown.
        played = {offline_uuid(name): 60
                  for name in ("Alex", "Steve")}
        (data / "places.json").write_text(json.dumps({"played": played}))
        server.start()
        for line in ("difficulty peaceful", "gamerule spawn_monsters false", "kill @e[type=minecraft:slime]"):
            server.console(line)
        alex.join(port)
        steve.join(port)
        server.console("op Alex")
        time.sleep(2)
        # Both mods are in this engine: staff-tools answers, the SMP does not register /invsee any more.
        results["staff_tools"] = alex.say("/staff log")
        assert not any("Unknown or incomplete command" in l for l in results["staff_tools"]), (
            "staff-tools isn't in the engine", results["staff_tools"])
        separate(server, steve, regions)
        results["money"] = money(server, alex, steve, bal)
        if crash:
            return crash_restart(server, alex, steve, out, crash)
        results["menus"] = menus(server, alex, steve, data, bal)
        results["rtp"] = rtp(server, alex, steve, data, regions)
        results["invsee"] = invsee_online(server, alex, steve)
        results["endersee"] = endersee_online(server, alex, steve)
        results["trade"] = trades_across(server, alex, steve, bal)
        results["offline"] = offline(server, alex, steve)
        results["alex_balance"] = balance(alex)
        assert results["alex_balance"] == bal["Alex"], (results["alex_balance"], bal)
        alex.quit()
        server.stop()
        economy = json.loads((data / "economy.json").read_text())
        uuids = {a["name"]: u for u, a in economy["accounts"].items()}
        assert set(uuids) == {"Alex", "Steve"}, economy
        results["staff_log"] = check_staff_log(server, uuids)
        results["audit"] = check_audit(data, bal, uuids)
        print(json.dumps({"proof": "smp-regions", "regions": regions, "ok": True, **results}, indent=2))
    finally:
        (out / "server.log").write_text("\n".join(server.lines))
        for c in (alex, steve):
            c.quit()
        if server.__dict__.get("process") and server.process.poll() is None:
            server.process.kill()
        try:
            for name in ("staff.log", "audit.log"):
                src = staff_log_path(server) if name == "staff.log" else data / name
                if src.exists():
                    shutil.copy(src, out / name)
        except (AssertionError, OSError):
            pass
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    args = sys.argv[1:]
    regions = "--regions" not in args or args[args.index("--regions") + 1] != "off"
    if "--regions" in args:
        i = args.index("--regions")
        del args[i:i + 2]
    crash = next((a for a in args if a in ("--crash", "--crash-planned", "--crash-staff", "--crash-split")), None)
    if crash:
        args.remove(crash)
        if not regions:
            raise SystemExit(f"{crash} requires regions on")
    engine, ctl, resources, out = args
    run(engine, ctl, resources, out, regions, crash)
