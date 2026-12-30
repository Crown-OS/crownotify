//! The toast strip on every output with the notifications role, and the notification center on
//! one output, all drawing the same core's snapshots.

use std::{collections::HashSet, sync::Arc};

use crownui::{
    Surfaces,
    prelude::{AnyView, AppConfig, View},
    surfaces::{Output, OutputId, Waker},
};
use tokio::sync::watch;

use crate::{
    config::Config,
    daemon::{RequestSender, Snapshot},
    profile::table::Profiles,
    ui::{CenterOutput, SystemTheme, Theme, Window, center, popup},
};

pub struct NotificationSurfaces {
    theme: SystemTheme,
    config: Config,
    requests: RequestSender,
    snapshots: watch::Receiver<Arc<Snapshot>>,
    center: CenterOutput,
    center_outputs: HashSet<OutputId>,
}

impl NotificationSurfaces {
    pub fn new(
        config: Config,
        requests: RequestSender,
        snapshots: watch::Receiver<Arc<Snapshot>>,
    ) -> Self {
        Self {
            theme: SystemTheme::default(),
            config,
            requests,
            snapshots,
            center: CenterOutput::default(),
            center_outputs: HashSet::new(),
        }
    }

    /// `view` in a window of its own, drawn in the theme of the system.
    fn themed<V, F>(&self, view: F) -> impl View + use<V, F>
    where
        V: View,
        F: FnOnce(Window) -> V + 'static,
    {
        let profiles = Profiles::new(&self.config);
        let requests = self.requests.clone();
        let snapshots = self.snapshots.clone();
        let window = move |theme: Theme| Window {
            theme,
            profiles,
            requests,
            snapshots,
        };
        self.theme
            .themed(self.config.appearance, move |theme| view(window(theme)))
    }
}

fn shows_toasts(output: &Output) -> bool {
    output
        .crown
        .as_ref()
        .is_none_or(|crown| crown.shell.notifications())
}

fn placement_key(toasts: bool, center: bool, theme_revision: u64) -> Option<u64> {
    (toasts || center).then_some(u64::from(toasts) | u64::from(center) << 1 | theme_revision << 2)
}

impl Surfaces for NotificationSurfaces {
    fn attach(&mut self, runner_waker: Waker) {
        let runner_waker = Arc::new(runner_waker);
        let theme_waker = Arc::clone(&runner_waker);
        self.theme.attach(Box::new(move || theme_waker()));
        self.center.attach(Box::new(move || runner_waker()));
    }

    fn placement(&mut self, output: &Output) -> Option<u64> {
        let opening = self.snapshots.borrow().center_open && !self.center.on_screen();
        let center = self.center.hosts(output, opening);
        if center {
            self.center_outputs.insert(output.id);
        } else {
            self.center_outputs.remove(&output.id);
        }
        placement_key(shows_toasts(output), center, self.theme.revision())
    }

    fn build(&mut self, output: &Output) -> Vec<(AnyView, AppConfig)> {
        let mut surfaces = Vec::with_capacity(2);
        if shows_toasts(output) {
            surfaces.push((self.themed(popup::popup).boxed(), popup::config()));
        }
        if self.center_outputs.contains(&output.id) {
            let seat = self.center.seat(output.id);
            surfaces.push((
                self.themed(move |window| center::center(window, Some(seat)))
                    .boxed(),
                center::config(),
            ));
        }
        surfaces
    }
}

#[cfg(test)]
mod tests {
    use super::placement_key;

    #[test]
    fn each_mix_of_surfaces_has_its_own_key() {
        let keys = [
            placement_key(true, false, 0),
            placement_key(false, true, 0),
            placement_key(true, true, 0),
        ];
        assert!(keys.iter().all(Option::is_some));
        assert_ne!(keys[0], keys[1]);
        assert_ne!(keys[1], keys[2]);
        assert_ne!(keys[0], keys[2]);
        assert_eq!(placement_key(false, false, 0), None);
    }

    #[test]
    fn a_new_theme_changes_the_key_of_an_output_that_shows_a_surface() {
        assert_ne!(placement_key(true, false, 0), placement_key(true, false, 1));
        assert_eq!(placement_key(false, false, 1), None);
    }
}
