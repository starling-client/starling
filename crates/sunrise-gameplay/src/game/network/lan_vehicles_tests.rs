//! A server player's ride tick clears its motion and fall like any other
//! passenger's (`Entity.rideTick`): falling and boarding a boat before landing
//! must not carry the fall onto the ground after dismounting (#1539).
use super::{ServerGame, server_side::ServerTurn};
use crate::game::native_guest_turn_tests::{
    admit_fixture_guests, with_guest_body, with_resident_guests,
};
use mod_api::EntityId;
use sunrise_core::geometry::Vec3;
use sunrise_gameplay_common::game::{
    boats_common::Boat, commands_common::Target, side_ops::player::PlayerSideGameExt as _,
};
use sunrise_sim::{
    lan::{guest::GuestMove, hub::CommittedMove},
    store::{
        base::{DEFAULT_MAX_AIR, EntityBase},
        cold::ColdBase,
    },
};

fn set_fall(game: &mut ServerGame<'_>, lp: &mut ServerTurn, conn: u32, fall: f64) {
    game.as_player(lp, conn, |_, lp| {
        lp.common
            .pl
            .player
            .as_mut()
            .expect("an acting guest body")
            .fall_distance = fall;
    })
    .expect("a guest in the hub");
}

fn fall_and_health(game: &mut ServerGame<'_>, lp: &mut ServerTurn, conn: u32) -> (f64, f32) {
    game.as_player(lp, conn, |_, lp| {
        let player = lp.common.pl.player.as_ref().expect("an acting guest body");
        (player.fall_distance, player.health.health())
    })
    .expect("a guest in the hub")
}

fn press_shift(game: &mut ServerGame<'_>, conn: u32) {
    let host = game.server.lan.as_mut().expect("a hub");
    let gi = host
        .hub
        .guests
        .connection_index(conn)
        .expect("the guest's row");
    // `PlayerInput` flag 32 is sneak.
    host.hub.guests.update(gi, |g| g.input = 32);
}

/// A landing move one tenth of a block down onto stone at `at`, from a body the
/// real move path (`commit_move`) would have placed there first.
fn land(game: &mut ServerGame<'_>, lp: &mut ServerTurn, conn: u32, at: [f64; 3]) {
    with_guest_body(game, conn, |parts| parts.body.set_position(at));
    game.guest_accepted_move(
        lp,
        conn,
        CommittedMove {
            horizontal_collision: false,
            from: [at[0], at[1] + 0.1, at[2]],
            jump_yaw: None,
            movement: GuestMove {
                position: at,
                delta: [0.0, -0.1, 0.0],
                on_ground: true,
                sneaking: false,
            },
        },
    );
}

#[test]
#[ignore = "daily"]
fn dismounting_a_boat_clears_the_fall_a_guest_brought_in() {
    with_resident_guests(|game| {
        game.with_turn(|game, lp| {
            game.set_difficulty_forced(lp, 2);
            let stone = game
                .pack
                .assets
                .registry
                .default_state("minecraft:stone")
                .expect("a stone state");
            for x in 2..=7 {
                for z in 4..=6 {
                    lp.common.lv.world.set(x, 63, z, stone).unwrap();
                }
            }
            admit_fixture_guests(game, lp, &[12, 13]);
            // A playing guest has finished its login screen: damage immunity
            // holds only until the client reports loaded.
            for conn in [12, 13] {
                game.server
                    .lan
                    .as_mut()
                    .unwrap()
                    .hub
                    .update_guest(conn, |g| {
                        g.loaded = true;
                        g.loading = false;
                        g.load_timeout = 0;
                    });
            }
            let at = Vec3::new(3.5, 64.0, 5.5);
            let mut boat = Boat::new("oak".into(), at, 0.0);
            boat.no_gravity = true;
            let base = EntityBase::new(
                EntityId::new(51).unwrap(),
                mod_api::__private::entity_types::OAK_BOAT,
                [0, 0, 0, 51],
                at,
                DEFAULT_MAX_AIR,
            );
            game.admit_new_boat(lp, base, ColdBase::new(), boat);

            // A guest drops far enough to hurt (nine blocks), then boards a
            // boat before landing.
            set_fall(game, lp, 12, 9.0);
            assert_eq!(fall_and_health(game, lp, 12), (9.0, 20.0));
            assert!(game.start_riding_target(lp, Target::Guest(12), Target::Boat(51), true));
            game.guest_boarded(lp, 12, None);
            game.guest_vehicle_tick(lp, 12);
            assert_eq!(game.side_guest_vehicle(lp, 12), Some(51));
            assert_eq!(
                fall_and_health(game, lp, 12),
                (0.0, 20.0),
                "the ride tick clears the fall the guest brought in"
            );

            // Sneak out and land; the landing move itself adds only 0.1.
            press_shift(game, 12);
            game.guest_vehicle_tick(lp, 12);
            assert_eq!(game.side_guest_vehicle(lp, 12), None);
            land(game, lp, 12, [3.5, 64.0, 5.5]);
            assert_eq!(
                fall_and_health(game, lp, 12),
                (0.0, 20.0),
                "leaving the boat before landing waives the earlier fall"
            );

            // Rejection control: the same landing without a ride still spends
            // the fall's six points above the three safe blocks (20 - 6 = 14).
            set_fall(game, lp, 13, 9.0);
            land(game, lp, 13, [6.5, 64.0, 5.5]);
            assert_eq!(
                fall_and_health(game, lp, 13),
                (0.0, 14.0),
                "the landing still hurts a guest that did not ride"
            );
        });
    });
}
