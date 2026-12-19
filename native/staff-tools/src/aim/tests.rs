use super::*;
use Dimension::Overworld;

const TARGET: Block = [0, 71, 10];

fn strafe() -> Track {
    let mut track = Track::default();
    for i in 0..5 {
        let eye = [-1.5 + f64::from(i), 71.5, 0.5];
        let goal = center(TARGET);
        let length = distance_sq(goal, eye).sqrt();
        let look = std::array::from_fn(|j| (goal[j] - eye[j]) / length);
        track.push(
            Overworld,
            Pose {
                tick: i as u64 * INTERVAL,
                eye,
                look,
            },
        );
    }
    track
}

fn wall(p: Block) -> Option<Cell> {
    Some(if (3..=4).contains(&p[2]) {
        Cell::Solid
    } else {
        Cell::Open
    })
}

#[test]
fn accepts_sustained_hidden_tracking_but_rejects_an_earlier_view() {
    let mut poses = strafe().poses;
    let window = geometry::tracking(&poses, TARGET).unwrap();
    assert_eq!(
        geometry::concealed(&poses, &window, TARGET, wall),
        Some(true)
    );
    assert_eq!(geometry::concealed(&poses, &window, TARGET, |_| None), None);
    assert_eq!(
        geometry::concealed(&poses, &window, TARGET, |_| Some(Cell::Open)),
        Some(false)
    );
    for pose in &mut poses {
        pose.tick += 4;
    }
    poses.push_front(Pose {
        tick: 0,
        eye: [0.5, 71.5, 5.5],
        look: [0., 0., 1.],
    });
    let window = geometry::tracking(&poses, TARGET).unwrap();
    assert_eq!(
        geometry::concealed(&poses, &window, TARGET, wall),
        Some(false)
    );
}

#[test]
fn a_dig_can_start_off_axis_but_a_prior_view_rules_out_the_route() {
    let mut monitor = Monitor::default();
    let mut track = strafe();
    track.poses.back_mut().unwrap().look = [1., 0., 0.];
    track.dig([0, 71, 3]);
    track.dig([0, 71, 4]);
    let dig = track.dig.unwrap();
    monitor.tracks.insert(1, track);
    let mut route = monitor.route(1, TARGET, dig).unwrap();
    assert_eq!(route.dig.rocks, 2);
    assert!(geometry::bearing_error(route.dig.pose, TARGET) > 90);
    assert_eq!(geometry::occluded(&route.poses, TARGET, wall), Some(true));
    route.poses.front_mut().unwrap().eye[2] = 6.;
    assert_eq!(geometry::occluded(&route.poses, TARGET, wall), Some(false));
    monitor.lost_through = Some(0);
    assert!(monitor.route(1, TARGET, dig).is_none());
}

#[test]
fn short_glances_and_fixed_bearings_are_ignored() {
    let mut poses = strafe().poses;
    poses[0].look = [1., 0., 0.];
    assert!(geometry::tracking(&poses, TARGET).is_none());
    for pose in &mut poses {
        pose.eye[0] = 0.5;
        pose.look = [0., 0., 1.];
    }
    assert!(geometry::tracking(&poses, TARGET).is_none());
}

#[test]
fn breaks_are_grouped_and_sample_history_is_bounded_and_dimension_local() {
    let mut track = Track::default();
    for i in 0..500 {
        track.push(
            Overworld,
            Pose {
                tick: i * INTERVAL,
                eye: [0.5, 71.5, 8.5],
                look: [0., 0., 1.],
            },
        );
    }
    assert_eq!(track.poses.len(), 150);
    assert!(track.first_break(2000, Overworld, Ore::Coal, TARGET));
    assert!(!track.first_break(2000, Overworld, Ore::Coal, [1, 71, 10]));
    assert!(!track.first_break(2000, Overworld, Ore::Coal, [0, 71, 18]));
    assert!(track.first_break(2000, Overworld, Ore::Iron, TARGET));
    track.push(
        Dimension::Nether,
        Pose {
            tick: 2000,
            eye: [0.5, 71.5, 8.5],
            look: [0., 0., 1.],
        },
    );
    assert_eq!(track.poses.len(), 1);
    assert!(!track.first_break(2000, Overworld, Ore::Coal, TARGET));
}

#[test]
fn wall_mined_after_tracking_counts_but_a_new_wall_does_not() {
    let mut monitor = Monitor::default();
    monitor.tracks.insert(1, strafe());
    for z in [3, 4] {
        monitor.edit(Edit {
            tick: 20,
            dim: Overworld,
            pos: [0, 71, z],
            removed_solid: true,
        });
    }
    let test = |monitor: &Monitor| {
        let c = monitor.candidate(1, TARGET).unwrap();
        geometry::concealed(&c.poses, &c.window, TARGET, |p| {
            if let Some(&solid) = c.changes.get(&p) {
                return Some(if solid { Cell::Solid } else { Cell::Open });
            }
            wall(p)
        })
    };
    assert_eq!(test(&monitor), Some(true));
    monitor.edit(Edit {
        tick: 24,
        dim: Overworld,
        pos: [0, 71, 3],
        removed_solid: false,
    });
    assert_eq!(test(&monitor), Some(false));
}

#[test]
fn old_reports_load_and_review_expires_with_bounded_evidence() {
    let mut data: xray::XrayState =
        serde_json::from_str(r#"{"players":{"a":{"name":"Alex"}}}"#).unwrap();
    let report = &mut data.players.get_mut("a").unwrap().aim;
    assert!(report.empty());
    for time in 0..1000 {
        report.record(Ore::Coal);
        report.add_hit(Hit {
            time,
            ore: Ore::Coal,
            pos: TARGET,
            turn: 20,
            error_tenths: 5,
        });
    }
    assert_eq!(report.recent.len(), 3);
    assert!(report.repeated(1000));
    assert!(!report.repeated(3_601_000));
    let bytes = serde_json::to_vec_pretty(&data).unwrap();
    assert_eq!(
        serde_json::from_slice::<xray::XrayState>(&bytes).unwrap(),
        data
    );
}
