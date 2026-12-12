//! The steps of a trade between two regions that touch inventories and money, apart from the game, so that what
//! they promise can be tested: nobody ends up with both offers, nobody with neither, and the money moves once.
//!
//! Between regions no one game holds both inventories, so a trade is a series of tasks (`trade_flow.rs`): A's offer
//! comes out where A is, B's goes out and A's goes in where B is, B's offer goes into A where A is. The rules here:
//!
//! * Nothing is paid until both offers are out of their inventories and A's can go into B's: the money moves in
//!   [`take_b`], at the point where every way back is still open. A payment that fails (a player spent it since the
//!   click) refuses the trade with both offers going home.
//! * From the payment on, the trade is made, and what is left is delivery, which `trade_flow.rs` does from the
//!   journal (`txlog.rs`): into the inventory where its new owner is, else into their mail, so that a player who
//!   left, a full inventory, a region that never runs the task, a world closing or a kill do not make a stack vanish,
//!   and nobody keeps what they were not given.
//! * What was refused before the payment goes back to the player it came from, the same way.

/// One player's inventory, in the game that holds them.
pub trait Inventory<S> {
    /// Takes this player's offer out, if all of it is still there and `incoming` will fit once it is out.
    fn take(&mut self, incoming: &[S]) -> Result<(), String>;
    /// Puts `stacks` in, every one whole or none.
    fn put(&mut self, stacks: &[S]) -> Result<(), String>;
}

/// Why a trade was refused, and who is to be named with it: the side whose inventory said no, if it was one.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    pub side: Option<usize>,
    pub why: String,
}

/// What step 2 (B's game) came to.
#[derive(Clone, Debug, PartialEq)]
pub enum Taken {
    /// Nothing was paid. A's offer is out of A, and B's is out of B only when `refusal.side` is None (it was the
    /// payment that failed): both go home.
    Refused { refusal: Refusal },
    /// The money moved and B's offer is out. A's offer is in B, or the caller delivers it (B's put may have been
    /// refused: a host fault, since room was checked when B's offer came out).
    Paid,
}

/// Step 2, where B is, with A's offer already out of A. `pay` moves the money and is called exactly once, only
/// when B's offer is out and A's fits, and only here.
pub fn take_b<S: Clone>(
    b: &mut impl Inventory<S>,
    offers: &[Vec<S>; 2],
    pay: impl FnOnce() -> Result<(), String>,
) -> Taken {
    if let Err(why) = b.take(&offers[0]) {
        return Taken::Refused {
            refusal: Refusal { side: Some(1), why },
        };
    }
    if let Err(why) = pay() {
        return Taken::Refused {
            refusal: Refusal { side: None, why },
        };
    }
    // Room was checked when B's offer came out, in this same task. A refusal here is left to the delivery.
    let _ = b.put(&offers[0]);
    Taken::Paid
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An inventory of whole stacks (each a number), `room` free cells.
    struct Bag {
        cells: Vec<u32>,
        room: usize,
        offer_slots: Vec<u32>,
    }

    impl Inventory<u32> for Bag {
        fn take(&mut self, incoming: &[u32]) -> Result<(), String> {
            if !self.offer_slots.iter().all(|s| self.cells.contains(s)) {
                return Err("no longer holds their offer".into());
            }
            let freed = self.offer_slots.len();
            if incoming.len() > self.room + freed {
                return Err("has no room".into());
            }
            self.cells.retain(|c| !self.offer_slots.contains(c));
            self.room += freed;
            Ok(())
        }
        fn put(&mut self, stacks: &[u32]) -> Result<(), String> {
            if stacks.len() > self.room {
                return Err("no room".into());
            }
            self.room -= stacks.len();
            self.cells.extend_from_slice(stacks);
            Ok(())
        }
    }

    fn b(room: usize) -> Bag {
        Bag {
            cells: vec![10, 20],
            room,
            offer_slots: vec![10],
        }
    }

    fn offers() -> [Vec<u32>; 2] {
        [vec![1], vec![10]]
    }

    #[test]
    fn a_trade_that_goes_through_pays_once_and_puts_the_first_offer_in() {
        let mut bag = b(1);
        let mut asked = 0;
        let out = take_b(&mut bag, &offers(), || {
            asked += 1;
            Ok(())
        });
        assert_eq!(out, Taken::Paid);
        assert_eq!(asked, 1);
        assert!(
            bag.cells.contains(&1) && !bag.cells.contains(&10),
            "A's offer in, B's out"
        );
    }

    #[test]
    fn a_player_who_has_no_room_refuses_the_trade_before_any_money_is_asked_for() {
        let mut bag = b(0);
        bag.offer_slots = vec![];
        let mut asked = 0;
        let out = take_b(&mut bag, &offers(), || {
            asked += 1;
            Ok(())
        });
        assert_eq!(asked, 0);
        assert!(matches!(
            out,
            Taken::Refused {
                refusal: Refusal { side: Some(1), .. }
            }
        ));
        assert_eq!(bag.cells, [10, 20], "B's inventory is as it was");
    }

    #[test]
    fn a_payment_that_fails_refuses_the_trade_with_no_side_named() {
        let mut bag = b(1);
        let out = take_b(&mut bag, &offers(), || {
            Err("one of you no longer has the money offered".into())
        });
        match out {
            Taken::Refused { refusal } => {
                assert_eq!(refusal.side, None);
                assert!(refusal.why.contains("money"));
            }
            other => panic!("{other:?}"),
        }
        assert!(!bag.cells.contains(&1), "A's offer was not put in");
        assert!(
            !bag.cells.contains(&10),
            "B's offer is out, for the caller to send home"
        );
    }

    #[test]
    fn a_put_that_is_refused_after_the_payment_is_left_to_the_delivery() {
        // B's offer freed one cell, but the host refuses the put anyway.
        struct Refuses(Bag);
        impl Inventory<u32> for Refuses {
            fn take(&mut self, incoming: &[u32]) -> Result<(), String> {
                self.0.take(incoming)
            }
            fn put(&mut self, _: &[u32]) -> Result<(), String> {
                Err("host fault".into())
            }
        }
        let mut bag = Refuses(b(1));
        assert_eq!(take_b(&mut bag, &offers(), || Ok(())), Taken::Paid);
        assert!(
            !bag.0.cells.contains(&1),
            "nothing was put in: A's offer is for the delivery"
        );
    }
}
