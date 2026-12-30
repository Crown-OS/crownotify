//! How the windows move under the user's motion policy, and what a change of it does to a move
//! in flight.

use std::sync::Arc;

use crownotify::{
    daemon::Snapshot,
    model::Notification,
    profile::table::Profiles,
    ui::{Theme, Window, center, popup},
};
use crowntest::{Query, Role, TestApp, role};
use crownui::prelude::{MotionPolicy, View};
use tokio::sync::watch;

const OUTPUT: (f32, f32) = (1440.0, 900.0);

fn mounted<V: View>(snapshot: Snapshot, view: impl FnOnce(Window) -> V) -> TestApp {
    let (requests, _) = calloop::channel::channel();
    let (_, snapshots) = watch::channel(Arc::new(snapshot));
    let window = Window {
        theme: Theme::light(),
        profiles: Profiles::default(),
        requests,
        snapshots,
    };
    TestApp::with_size(view(window), OUTPUT.0, OUTPUT.1)
}

fn mail() -> Notification {
    Notification::builder("Mail").id(1).summary("Ada").build()
}

fn card() -> Query {
    role(Role::ListItem)
}

fn left_edge(app: &mut TestApp, query: Query) -> f32 {
    app.find(query).bounds.min_x()
}

/// Turns motion off while `query` moves in, and checks that it lands and stays.
fn assert_lands_when_motion_goes(app: &mut TestApp, query: impl Fn() -> Query) {
    app.advance_ms(100);
    let moving = left_edge(app, query());
    assert!(app.ui().wants_animation_frame());

    app.set_motion_policy(MotionPolicy::None);
    app.advance_ms(33);
    let landed = left_edge(app, query());
    assert!(landed < moving, "{landed} is not further in than {moving}");
    assert!(!app.ui().wants_animation_frame());
    app.settle();
    assert_eq!(left_edge(app, query()), landed);
}

#[test]
fn a_toast_that_is_coming_in_lands_when_motion_is_turned_off() {
    let mut app = mounted(
        Snapshot {
            toasts: vec![mail()],
            ..Snapshot::default()
        },
        popup::popup,
    );
    assert_lands_when_motion_goes(&mut app, card);
}

#[test]
fn a_center_that_is_sliding_in_lands_when_motion_is_turned_off() {
    let mut app = mounted(
        Snapshot {
            center_open: true,
            history: vec![mail()],
            ..Snapshot::default()
        },
        |window| center::center(window, None),
    );
    assert_lands_when_motion_goes(&mut app, || role(Role::Text).name("Notifications"));
}
