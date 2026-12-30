//! The CrownOS theme the windows are drawn in.
//!
//! A [`Theme`] is handed by value to every view, so a window does not change colours in place:
//! an edit of the theme moves [`SystemTheme::revision`] on, which puts new windows on the outputs.

use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicU64, Ordering},
};

use crownui::{
    kit,
    prelude::{Runtime, View, component},
    surfaces::Waker,
};

use crate::{config::AppearancePreference, ui::theme::Theme, util::lock::lock};

#[derive(Clone, Default)]
pub struct SystemTheme(Arc<Shared>);

#[derive(Default)]
struct Shared {
    palette: Mutex<PaletteState>,
    revision: AtomicU64,
    runner_waker: OnceLock<Waker>,
}

#[derive(Default)]
struct PaletteState {
    drawn: Option<Theme>,
    pending: Option<Theme>,
    editing: usize,
}

/// A theme change rebuilds the windows. Wait until all open replies are safe.
struct ReplyGuard {
    system: SystemTheme,
}

impl Drop for ReplyGuard {
    fn drop(&mut self) {
        let mut palette = lock(&self.system.0.palette);
        palette.editing -= 1;
        if palette.editing == 0
            && let Some(pending) = palette.pending.take()
        {
            palette.drawn = Some(pending);
            drop(palette);
            self.system.redraw();
        }
    }
}

impl SystemTheme {
    pub fn attach(&self, runner_waker: Waker) {
        let _ = self.0.runner_waker.set(runner_waker);
    }

    /// Moves on each time the windows have to be built again.
    pub fn revision(&self) -> u64 {
        self.0.revision.load(Ordering::Relaxed)
    }

    /// Builds `view` in the theme that `preference` and the CrownOS settings give, and follows
    /// those settings while it is mounted.
    pub fn themed<V, F>(&self, preference: AppearancePreference, view: F) -> impl View + use<V, F>
    where
        V: View,
        F: FnOnce(Theme) -> V + 'static,
    {
        let followed = self.clone();
        component(move |cx| {
            cx.provide(followed.clone());
            let settings = kit::provide_configured_theme(cx);
            let resolve = move |runtime: &mut Runtime| {
                settings.with(runtime, |settings| Theme::configured(preference, settings))
            };
            let theme = followed.for_window(resolve(cx));
            cx.effect(move |runtime| followed.follow(resolve(runtime)));
            view(theme)
        })
    }

    fn for_window(&self, configured: Theme) -> Theme {
        let palette = lock(&self.0.palette);
        if palette.editing > 0 {
            palette.drawn.unwrap_or(configured)
        } else {
            configured
        }
    }

    fn keep_reply(&self) -> ReplyGuard {
        lock(&self.0.palette).editing += 1;
        ReplyGuard {
            system: self.clone(),
        }
    }

    pub(crate) fn protect_reply(
        cx: &mut crownui::prelude::Cx,
        editing: impl Fn(&mut Runtime) -> bool + 'static,
    ) {
        let Some(theme) = cx.environment::<Self>() else {
            return;
        };
        let system = theme.get(cx);
        let mut guard = None;
        cx.effect(move |runtime| {
            if editing(runtime) {
                guard.get_or_insert_with(|| system.keep_reply());
            } else {
                guard = None;
            }
        });
    }

    fn follow(&self, theme: Theme) {
        let mut palette = lock(&self.0.palette);
        let previous = *palette.drawn.get_or_insert(theme);
        if palette.editing > 0 {
            palette.pending = (previous != theme).then_some(theme);
        } else if previous != theme {
            palette.drawn = Some(theme);
            drop(palette);
            self.redraw();
        }
    }

    fn redraw(&self) {
        self.0.revision.fetch_add(1, Ordering::Relaxed);
        if let Some(wake_runner) = self.0.runner_waker.get() {
            wake_runner();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_theme_that_differs_from_the_drawn_one_builds_the_windows_again() {
        let system = SystemTheme::default();
        system.follow(Theme::light());
        system.follow(Theme::light());
        assert_eq!(system.revision(), 0);

        system.follow(Theme::dark());
        assert_eq!(system.revision(), 1);
    }

    #[test]
    fn two_windows_that_see_the_same_edit_build_the_windows_again_once() {
        let system = SystemTheme::default();
        let other_window = system.clone();
        system.follow(Theme::light());
        other_window.follow(Theme::light());

        system.follow(Theme::dark());
        other_window.follow(Theme::dark());
        assert_eq!(system.revision(), 1);
    }

    #[test]
    fn redraw_waits_for_the_last_reply_and_uses_the_latest_theme() {
        let system = SystemTheme::default();
        system.follow(Theme::light());
        let first = system.keep_reply();
        let second = system.keep_reply();
        system.follow(Theme::dark());
        assert_eq!(system.for_window(Theme::dark()), Theme::light());
        drop(first);
        assert_eq!(system.revision(), 0);
        drop(second);
        assert_eq!(system.revision(), 1);
        let guard = system.keep_reply();
        system.follow(Theme::light());
        system.follow(Theme::dark());
        drop(guard);
        assert_eq!(system.revision(), 1);
    }
}
